//! Before a local folder becomes a pair: whether registering it would be refused, and what its
//! first pass would walk ([`SyncEngine::survey_pair`]); then the same with a token
//! ([`SyncEngine::prepare_pair`]), which registers the pair once confirmed
//! ([`SyncEngine::confirm_pair`]).

use std::{
	path::{Path, PathBuf},
	sync::{Arc, Mutex, MutexGuard, PoisonError, atomic::AtomicBool},
};

use filen_types::fs::ParentUuid;
use uuid::Uuid;

pub use self::preparations::PreparationRefused;
pub(super) use self::preparations::Preparations;
use self::preparations::{Bound, RootsKey, Stopped};
use super::{PairOverlap, StopOnDrop, SyncEngine, closing};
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
		watch::RootIdentity,
	},
};

/// What a new pair would be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairParams {
	/// The local folder, in any spelling. It must exist and be a directory: a missing root is
	/// refused here rather than surfacing a pass later as an incomplete scan that holds every
	/// deletion. The pair stores it canonical, so its identity (and the anchor every write is
	/// confined under) does not move with a symlink, and as text, so the canonical path must be
	/// valid UTF-8. On Windows it is stored without the verbatim prefix (`C:\x`, not `\\?\C:\x`)
	/// where `dunce` can drop it, so every caller reads back a root it can show and hand to the
	/// shell; a path the plain form could mean another directory by (a long path, a reserved name)
	/// keeps the prefix, as does a UNC share (`\\?\UNC\server\share`).
	pub local_root: PathBuf,
	/// The remote folder: the drive root or a directory in it. A pair rooted at the drive root
	/// never syncs the `.filen` directory at its top, in any case, which Filen's apps keep the
	/// account's own data in.
	pub remote_root: Uuid,
	/// How the pair would sync. Roots a pair is registered for already in another mode are refused
	/// ([`PairRefusal::RegisteredWithMode`]) rather than switched: a pair's direction decides
	/// whether its next pass overwrites the local copy or the remote one, far too consequential to
	/// change as a side effect of registering. [`SyncEngine::reconfigure_pair`] changes it.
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

impl PairSurvey {
	/// The survey of `params` refused with `refusal` before anything was walked or asked of the
	/// server.
	fn refused(
		params: &PairParams,
		local_root: PathBuf,
		existing_pair: Option<PairId>,
		refusal: Error,
	) -> Self {
		Self {
			refusal: Some(refusal),
			..Self::unwalked(params, local_root, existing_pair)
		}
	}

	/// The survey of `params` before anything was walked or asked of the server, with no refusal.
	fn unwalked(params: &PairParams, local_root: PathBuf, existing_pair: Option<PairId>) -> Self {
		Self {
			local_root,
			remote_root: params.remote_root,
			mode: params.mode,
			existing_pair,
			refusal: None,
			remote: None,
			local: LocalSurvey::default(),
		}
	}
}

/// What [`SyncEngine::prepare_pair`] found: a token that registers the pair, or why registering it
/// would be refused. The survey's own [`refusal`](PairSurvey::refusal) is `None` in either: a
/// refusal is [`Refused`](Self::Refused)'s.
#[derive(Debug)]
pub enum PairPreparation {
	/// The pair can be registered.
	Confirmable {
		/// Registers the pair through [`SyncEngine::confirm_pair`].
		token: String,
		/// What the pair would cover.
		survey: PairSurvey,
	},
	/// Registering the pair would be refused, so there is no token. Nothing was walked.
	Refused {
		/// Why: a [`PairRefusal`] or a [`PairOverlap`], carried as the error's source.
		refusal: Error,
		/// The roots and the mode, as [`PairSurvey`] gives them for a refused survey: the counts
		/// zero, the lists empty and no remote root check.
		survey: PairSurvey,
	},
}

impl PairPreparation {
	/// The preparation of `params` refused with `refusal` before it had a pair to name, anything
	/// walked or anything asked of the server.
	fn refused(params: &PairParams, local_root: PathBuf, refusal: Error) -> Self {
		Self::Refused {
			refusal,
			survey: PairSurvey::unwalked(params, local_root, None),
		}
	}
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
	/// The local root resolved to `prepared` when it was prepared, and resolves to `now`, another
	/// directory, at the confirmation: the root, or a directory on the way to it, was replaced (by
	/// a link elsewhere, or by a directory made where it was). `now` is the same path as `prepared`
	/// when only the directory there changed. [`ErrorKind::InvalidState`].
	#[error(
		"sync pair local root {prepared:?} resolves to another directory, {now:?}, since it was prepared"
	)]
	LocalRootChanged {
		/// The canonical local root when it was prepared.
		prepared: PathBuf,
		/// What it resolves to now.
		now: PathBuf,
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
			| Self::LocalRootChanged { .. }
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
		let (canonical, local) = match resolve_local_root(&params.local_root) {
			Ok(resolved) => resolved,
			Err(refusal) => {
				return Ok(PairSurvey::refused(
					params,
					// The survey owns the root it names; `params` stays the caller's.
					params.local_root.clone(),
					None,
					refusal.into(),
				));
			}
		};
		self.survey_resolved(params, canonical, &local, StopOnDrop::new(), progress)
			.await
	}

	/// [`survey_pair`](Self::survey_pair) once the local root has resolved to `canonical` (`local` as
	/// text). The walk stops on `walk`'s flag, and when `walk` is dropped.
	async fn survey_resolved(
		&self,
		params: &PairParams,
		canonical: PathBuf,
		local: &str,
		walk: StopOnDrop,
		progress: &mut (dyn FnMut(LocalScanProgress) + Send),
	) -> Result<PairSurvey, Error> {
		let PairParams {
			remote_root, mode, ..
		} = *params;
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
			return Ok(PairSurvey::refused(
				params,
				canonical,
				existing_pair,
				refusal.into(),
			));
		}
		match self.check_roots_free(&canonical, local, remote_root).await {
			Ok(()) => {}
			Err(error) if error.downcast_ref::<PairOverlap>().is_some() => {
				return Ok(PairSurvey::refused(params, canonical, existing_pair, error));
			}
			Err(error) => return Err(error),
		}
		let remote = match self.check_remote_root(remote_root).await {
			Ok(remote) => remote,
			Err(refusal) => {
				return Ok(PairSurvey::refused(
					params,
					canonical,
					existing_pair,
					refusal.into(),
				));
			}
		};

		let user_ignore = self.user_ignore().await?;
		let user = parse_user_ignore(&user_ignore);
		let user_unparsed = user.is_err();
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

	/// [`survey_pair`](Self::survey_pair), then a token that registers what it surveyed through
	/// [`confirm_pair`](Self::confirm_pair). Nothing is registered here, so no pass can run for
	/// these roots before the confirmation.
	///
	/// The token is 256 random bits in hex, bound to the canonical local root (and the directory it
	/// is when the prepare begins), the remote root and the mode, and kept in memory only: it dies
	/// with the engine. A refused survey gets none: the preparation is
	/// [`PairPreparation::Refused`].
	///
	/// A later prepare of the same local and remote roots, in any mode, supersedes this one once its
	/// local root resolves, whether it is then refused or issues a token; one whose local root does
	/// not resolve has no roots to supersede by, and supersedes nothing. A token already issued is
	/// refused at confirmation as [`PreparationRefused::Superseded`], and a prepare still walking
	/// stops and fails with [`ErrorKind::Cancelled`], carrying that same
	/// [`PreparationRefused::Superseded`] as its source. One stopped by
	/// [`cancel_preparations`](Self::cancel_preparations) fails with [`ErrorKind::Cancelled`] and no
	/// source. Dropping the future stops the walk, and leaves no token.
	///
	/// Returns once the survey is done, reporting how far its walk has got to `progress` meanwhile,
	/// as [`survey_pair`](Self::survey_pair) does. `Err` as for [`survey_pair`](Self::survey_pair),
	/// and when the prepare is stopped as above.
	pub async fn prepare_pair(
		&self,
		params: &PairParams,
		progress: &mut (dyn FnMut(LocalScanProgress) + Send),
	) -> Result<PairPreparation, Error> {
		let (canonical, local) = match resolve_local_root(&params.local_root) {
			Ok(resolved) => resolved,
			// With no canonical root there is nothing to supersede by: such a refusal begins no
			// preparation.
			Err(refusal) => {
				return Ok(PairPreparation::refused(
					params,
					// The survey owns the root it names; `params` stays the caller's.
					params.local_root.clone(),
					refusal.into(),
				));
			}
		};
		// Begun as soon as the roots are known, before anything else can refuse the prepare, so that
		// every prepare of these roots supersedes the earlier ones, refused or not. The key owns its copy of the root's text: the
		// running entry outlives this call's borrow.
		let running =
			RunningPrepare::begin(&self.preparations, (local.clone(), params.remote_root));
		// Taken before the walk, so that a directory swapped in while it runs fails the confirmation.
		let identity = match RootIdentity::of(&canonical) {
			Ok(identity) => identity,
			Err(source) => {
				let refusal = PairRefusal::LocalRootUnresolvable {
					path: params.local_root.clone(),
					source,
				};
				return Ok(PairPreparation::refused(params, canonical, refusal.into()));
			}
		};
		let mut survey = self
			.survey_resolved(params, canonical, &local, running.walk(), progress)
			.await?;
		if let Some(refusal) = survey.refusal.take() {
			return Ok(PairPreparation::Refused { refusal, survey });
		}
		let bound = Bound {
			// The survey goes back to the caller, and the token keeps the root it was issued for.
			local_root: survey.local_root.clone(),
			local,
			identity,
			remote_root: params.remote_root,
			mode: params.mode,
		};
		let token = running.finish(bound).map_err(stopped)?;
		Ok(PairPreparation::Confirmable { token, survey })
	}

	/// Register the pair `token`'s preparation surveyed, and return its id. Its first pass is a
	/// whole one, as every new pair's is; [`import_legacy_state`](Self::import_legacy_state), if
	/// wanted, comes before it. For roots and a mode a pair already has, that pair's id comes back
	/// and the token is spent all the same.
	///
	/// The registration's checks run again, as the world may have changed since the prepare: a
	/// local root that no longer resolves, or now resolves to another directory than the one the
	/// prepare began on ([`PairRefusal::LocalRootChanged`]; compared by the file system's identity
	/// of it, not by its path, so a case-only rename on a case-insensitive volume is the same
	/// directory, and the pair stores the root's spelling now), a pair registered since for
	/// overlapping roots ([`PairOverlap`]) or for these roots in another mode ([`PairRefusal::RegisteredWithMode`])
	/// refuse the confirmation, as the source of the error. The remote root is not checked again:
	/// the first pass reads it. A refused or failed confirmation leaves the token confirmable, so it
	/// can be retried once the cause is gone.
	///
	/// A token is refused with a [`PreparationRefused`] source and [`ErrorKind::InvalidState`] when
	/// it is unknown to this engine, confirmed already, or superseded by a later prepare of the same
	/// roots. No time expires a token. A prepare that supersedes a token once its confirmation has
	/// checked the local root does not stop that confirmation: the pair is registered, and the later
	/// token then confirms as the same pair, or is refused for its mode.
	pub async fn confirm_pair(&self, token: &str) -> Result<PairId, Error> {
		// Taken before the token is read, so two confirmations of it register one pair: the second
		// finds it used.
		let registering = self.registrations.lock().await;
		// Copied out from under the lock, which must not be held over the file system calls below:
		// the token stays confirmable until the registration lands.
		let prepared = lock_preparations(&self.preparations)
			.live(token)?
			.local_root
			.clone();
		let (canonical, local) = resolve_local_root(&prepared)?;
		let now =
			RootIdentity::of(&canonical).map_err(|source| PairRefusal::LocalRootUnresolvable {
				path: prepared.clone(),
				source,
			})?;
		// Read again: `registering` keeps it from being used meanwhile, but not from being superseded.
		let (remote_root, mode) = {
			let preparations = lock_preparations(&self.preparations);
			let bound = preparations.live(token)?;
			if bound.identity != now {
				return Err(PairRefusal::LocalRootChanged {
					prepared,
					now: canonical,
				}
				.into());
			}
			(bound.remote_root, bound.mode)
		};
		let pair = self
			.register_pair(&registering, &canonical, local, remote_root, mode)
			.await?;
		lock_preparations(&self.preparations).mark_used(token, pair);
		Ok(pair)
	}

	/// Stop every [`prepare_pair`](Self::prepare_pair) still walking; each fails with
	/// [`ErrorKind::Cancelled`]. Tokens already issued stay confirmable. For closing the engine
	/// while a prepare may be running.
	pub fn cancel_preparations(&self) {
		lock_preparations(&self.preparations).cancel_all();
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

/// A prepare's entry among the running ones ([`Preparations`]), abandoned when this is dropped: a
/// prepare that fails, is refused or is dropped leaves nothing running.
struct RunningPrepare<'a> {
	preparations: &'a Mutex<Preparations>,
	key: RootsKey,
	id: u64,
	/// The flag the prepare's walk stops on, which a later prepare of the same roots or
	/// [`SyncEngine::cancel_preparations`] sets.
	stop: Arc<AtomicBool>,
}

impl<'a> RunningPrepare<'a> {
	fn begin(preparations: &'a Mutex<Preparations>, key: RootsKey) -> Self {
		// The key is cloned for the registry, which keys the running entry by it as this does.
		let (id, stop) = lock_preparations(preparations).begin(key.clone());
		Self {
			preparations,
			key,
			id,
			stop,
		}
	}

	/// What the prepare's walk stops on: the shared flag, set as well when the walk's future is
	/// dropped.
	fn walk(&self) -> StopOnDrop {
		StopOnDrop(Arc::clone(&self.stop))
	}

	/// The token for `bound`, unless the prepare was stopped.
	fn finish(self, bound: Bound) -> Result<String, Stopped> {
		lock_preparations(self.preparations).finish(&self.key, self.id, bound)
	}
}

impl Drop for RunningPrepare<'_> {
	fn drop(&mut self) {
		lock_preparations(self.preparations).abandon(&self.key, self.id);
	}
}

/// The registry, whatever a panic while it was held left: each of its transitions completes or
/// changes nothing that a later one relies on.
fn lock_preparations(preparations: &Mutex<Preparations>) -> MutexGuard<'_, Preparations> {
	preparations.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The error a prepare stopped before it got its token fails with.
fn stopped(stopped: Stopped) -> Error {
	match stopped {
		Stopped::Superseded => Error::custom_with_source(
			ErrorKind::Cancelled,
			PreparationRefused::Superseded,
			None::<&str>,
		),
		Stopped::Closing => closing(),
	}
}

impl From<PreparationRefused> for Error {
	fn from(refused: PreparationRefused) -> Self {
		Self::custom_with_source(ErrorKind::InvalidState, refused, None::<&str>)
	}
}

// The tokens and the running prepares, as plain state.
mod preparations;
#[cfg(test)]
mod tests;
