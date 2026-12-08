//! What a pass failed at, once per time it did ([`SyncReport::failures`]).
//!
//! [`SyncReport::failures`]: crate::sync_engine::SyncReport::failures

use std::{fmt, sync::Arc};

use filen_macros::js_type;

use super::{
	SyncProblemCause,
	cause::{of_database, of_pass},
	level_of, path_of, rule_cause, rule_path, scan_cause,
};
use crate::{
	Error, ErrorKind,
	sync_engine::{
		HaltReason,
		apply::{LOCK_FAILURE, STORE_FAILURE, UNREAD_PLAN},
		engine::db_error_kind,
		ignore::RuleError,
		plan::SyncAction,
		scan::ScanError,
	},
};

/// One thing a pass failed at: an action, or a step of the pass's own such as taking the drive lock
/// or recording what it did. A pass that fails at the same thing twice has two of these, where its
/// [`problems`](crate::sync_engine::SyncReport::problems) name it once.
///
/// It reads as a line naming what failed and why, for people and logs, not to be parsed:
/// [`step`](Self::step), [`cause`](Self::cause) and the [`error`](Self::error)'s kind are what a
/// program tells failures apart by.
#[derive(Debug, Clone)]
#[js_type(export, no_deser, no_default, napi)]
pub struct SyncFailure {
	/// The path it failed at, relative to the pair's roots and `/`-joined; `""` for the pair as a
	/// whole. For a name that is not valid UTF-8, its lossy rendering, and for an ignore file that
	/// could not be used, the file's path (`""` for the device-wide user patterns).
	pub rel_path: String,
	/// What the pass was doing.
	pub step: SyncFailureStep,
	/// What the error says is wrong, as the pass's problems classify it.
	pub cause: SyncProblemCause,
	/// The error itself. Shared because [`Error`] is not `Clone`, and one failure is kept by the
	/// report, by the problem it is and by what stopped the pass.
	pub error: Arc<Error>,
}

/// What a pass was doing when it failed (see [`SyncFailure::step`]).
// New steps go last: the bindings number them by position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[js_type(export, no_deser, no_default, napi)]
pub enum SyncFailureStep {
	/// Uploading a local file.
	Upload,
	/// Downloading a remote file.
	Download,
	/// Creating a remote directory.
	CreateRemoteDir,
	/// Creating a local directory.
	CreateLocalDir,
	/// Moving or renaming a remote item.
	MoveRemote,
	/// Moving or renaming a local item.
	MoveLocal,
	/// Moving a remote item to the trash.
	TrashRemote,
	/// Moving a local item into the pair's quarantine bin.
	DeleteLocal,
	/// Recording a path both sides already agree on.
	AdoptBaseline,
	/// Taking the drive lock, without which the pass applied nothing.
	DriveLock,
	/// Reading the plan the pass staged.
	ReadPlan,
	/// Recording an action that landed, for the deletions after it.
	RecordWritten,
	/// Recording which paths failed and which landed.
	RecordOutcome,
	/// Reading the local side.
	LocalScan,
	/// Reading the ignore rules that are not in a local `.filenignore`: the device-wide user
	/// patterns and the remote rule files.
	IgnoreRules,
	/// Forgetting the hash mismatches of remote files that changed since.
	ForgetMismatch,
	/// Forgetting the failure counts of paths that need nothing any more.
	ForgetFailures,
	/// Dropping the records of paths the ignore rules now hide, and recording what they hide.
	UntrackIgnored,
	/// Recording that the pair completed its first pass.
	FirstPass,
	/// Recording a restoration of held deletions, before it is carried out.
	Restore,
	/// Recording that a restoration of held deletions ended.
	EndRestore,
	/// Recording a conflict, which holds its path until it is resolved.
	RecordConflict,
	/// The pass as a whole, which failed outright (see
	/// [`SyncEvent::PassFailed`](crate::sync_engine::SyncEvent::PassFailed)).
	Pass,
	/// Watching the pair: a watch loop that ended without saying how, as the bindings report it in
	/// the watch's status.
	Watch,
	/// Recording the links Windows keeps from being read that a clean pass left out.
	ProtectedLinks,
}

impl SyncFailureStep {
	/// The step that carries out `action`.
	pub(in crate::sync_engine) fn of(action: &SyncAction) -> Self {
		match action {
			SyncAction::UploadFile { .. } => Self::Upload,
			SyncAction::DownloadFile { .. } => Self::Download,
			SyncAction::CreateRemoteDir { .. } => Self::CreateRemoteDir,
			SyncAction::CreateLocalDir { .. } => Self::CreateLocalDir,
			SyncAction::MoveRemote { .. } => Self::MoveRemote,
			SyncAction::MoveLocal { .. } => Self::MoveLocal,
			SyncAction::TrashRemote { .. } => Self::TrashRemote,
			SyncAction::DeleteLocal { .. } => Self::DeleteLocal,
			SyncAction::AdoptBaseline { .. } => Self::AdoptBaseline,
			SyncAction::Conflict { .. } => Self::RecordConflict,
		}
	}
}

impl SyncFailure {
	/// A failure at `rel_path` of `step`, of `error`, which says `cause` is wrong.
	pub(in crate::sync_engine) fn new(
		rel_path: &str,
		step: SyncFailureStep,
		cause: SyncProblemCause,
		error: Arc<Error>,
	) -> Self {
		Self {
			rel_path: rel_path.to_owned(),
			step,
			cause,
			error,
		}
	}

	/// The failure of `action`, of `error`, which says `cause` is wrong.
	pub(in crate::sync_engine) fn of_action(
		action: &SyncAction,
		cause: SyncProblemCause,
		error: &Arc<Error>,
	) -> Self {
		Self::new(
			action.rel_path(),
			SyncFailureStep::of(action),
			cause,
			Arc::clone(error),
		)
	}

	/// A failure of `step` the pass words itself, `line` saying what it could not do (see
	/// [`FailureLine`]).
	pub(in crate::sync_engine) fn worded(
		rel_path: String,
		step: SyncFailureStep,
		line: FailureLine,
	) -> Self {
		Self {
			rel_path,
			step,
			cause: line.cause(),
			error: Arc::new(line.into()),
		}
	}

	/// This failure as `line` words it, at its path and step and with its cause: `line` gets that
	/// cause and this failure's error, which the error of the one it makes holds.
	pub(in crate::sync_engine) fn reworded(
		&self,
		line: impl FnOnce(SyncProblemCause, Arc<Error>) -> FailureLine,
	) -> Self {
		// A second failure beside this one, which whoever has this one keeps: it needs a path of
		// its own.
		let rel_path = self.rel_path.clone();
		Self::worded(
			rel_path,
			self.step,
			line(self.cause, Arc::clone(&self.error)),
		)
	}

	/// The failure of the local scan that is `error`, which the pass's problems list too.
	pub(in crate::sync_engine) fn of_scan(error: &Arc<ScanError>) -> Self {
		let rel_path = path_of(error).map_or_else(
			|| match error.as_ref() {
				ScanError::IgnoreRules(parse) => rule_path(&parse.level),
				ScanError::Io { .. } | ScanError::Loop { .. } | ScanError::NonUtf8Name { .. } => {
					String::new()
				}
			},
			str::to_owned,
		);
		Self::worded(
			rel_path,
			SyncFailureStep::LocalScan,
			FailureLine::Scan(Arc::clone(error)),
		)
	}

	/// The failure to read the rules that is `error`, which the pass's problems list too.
	pub(in crate::sync_engine) fn of_rules(error: &Arc<RuleError>) -> Self {
		Self::worded(
			rule_path(level_of(error)),
			SyncFailureStep::IgnoreRules,
			FailureLine::Rules(Arc::clone(error)),
		)
	}
}

/// It reads as the line a pass reported it by when its failures were text: `<path>: <error>`, or
/// the error alone for the pair, with the words of the step around it where the pass has them, as
/// in `failed to acquire the drive lock: <error>`.
impl fmt::Display for SyncFailure {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let Self {
			rel_path,
			step,
			cause: _,
			error,
		} = self;
		if let Some(line) = error.downcast_ref::<FailureLine>() {
			return line.fmt(f);
		}
		match step {
			SyncFailureStep::DriveLock => write!(f, "{LOCK_FAILURE}: {error}"),
			SyncFailureStep::RecordOutcome => {
				write!(f, "recording this pass's path outcomes: {error}")
			}
			SyncFailureStep::UntrackIgnored => write!(f, "untracking ignored paths: {error}"),
			SyncFailureStep::Restore => write!(
				f,
				"the held deletions were not restored, since {error}; they stay held"
			),
			SyncFailureStep::Upload
			| SyncFailureStep::Download
			| SyncFailureStep::CreateRemoteDir
			| SyncFailureStep::CreateLocalDir
			| SyncFailureStep::MoveRemote
			| SyncFailureStep::MoveLocal
			| SyncFailureStep::TrashRemote
			| SyncFailureStep::DeleteLocal
			| SyncFailureStep::AdoptBaseline
			| SyncFailureStep::ReadPlan
			| SyncFailureStep::RecordWritten
			| SyncFailureStep::LocalScan
			| SyncFailureStep::IgnoreRules
			| SyncFailureStep::ForgetMismatch
			| SyncFailureStep::ForgetFailures
			| SyncFailureStep::FirstPass
			| SyncFailureStep::EndRestore
			| SyncFailureStep::RecordConflict
			| SyncFailureStep::Pass
			| SyncFailureStep::Watch
			| SyncFailureStep::ProtectedLinks => {
				if rel_path.is_empty() {
					write!(f, "{error}")
				} else {
					write!(f, "{rel_path}: {error}")
				}
			}
		}
	}
}

/// The error of a failure the pass words around what went wrong, where the words say more than its
/// path and its step: a count of what it could not write, a scan error naming its own path, or what
/// stopped the pass. Its message is the failure's line (see [`SyncFailure`]'s `Display`), and the
/// error it is made into ([`Error::worded`]) is of the kind of what went wrong, with it as the inner
/// error: downcasting that error reaches what went wrong, which each variant holds as its source,
/// and a server's code on it.
#[derive(Debug, thiserror::Error)]
pub(in crate::sync_engine) enum FailureLine {
	/// What the local scan could not read.
	#[error("local scan: {0}")]
	Scan(#[source] Arc<ScanError>),
	/// Rules the pass could not use.
	#[error("{0}")]
	Rules(#[source] Arc<RuleError>),
	/// A write of what the pass learned about its paths that the store refused.
	#[error("{0}")]
	NotRecorded(#[source] NotRecorded),
	/// The hash mismatches of `count` remote files that changed since were not forgotten.
	#[error("forgetting the hash mismatch of {count} remote file(s) failed: {error}")]
	MismatchesNotForgotten {
		count: usize,
		#[source]
		error: Error,
	},
	/// The failure counts of `count` paths that need nothing any more were not forgotten.
	#[error("forgetting the failure count of {count} path(s) failed: {error}")]
	FailuresNotForgotten {
		count: usize,
		#[source]
		error: Error,
	},
	/// A pass that halted on `reason` ([`HaltReason::held_line`]), at an action that ran into it
	/// whose own error is `error`, or at one it held back before any did. It says `cause` is wrong.
	#[error("{}", .reason.held_line())]
	Halted {
		reason: HaltReason,
		cause: SyncProblemCause,
		#[source]
		error: Option<Arc<Error>>,
	},
	/// A pass that a record of work already done, which could not be written, stopped: `error` is
	/// the error of the store's failure, which says `cause` is wrong.
	#[error("{}", STORE_FAILURE)]
	RecordNotWritten {
		cause: SyncProblemCause,
		#[source]
		error: Arc<Error>,
	},
	/// A pass that a read of its staged plan, which failed, stopped: `error` is the error of the
	/// store's failure, which says `cause` is wrong.
	#[error("{}", UNREAD_PLAN)]
	UnreadPlan {
		cause: SyncProblemCause,
		#[source]
		error: Arc<Error>,
	},
}

impl FailureLine {
	/// The kind of error it is: that of what went wrong, or for a halt the kind its condition names
	/// ([`HaltReason::error_kind`]), which tells a full side from a remote out of reach.
	fn kind(&self) -> ErrorKind {
		match self {
			Self::Scan(error) => error.kind(),
			Self::Rules(error) => error.kind(),
			Self::NotRecorded(error) => db_error_kind(error.store_error()),
			Self::MismatchesNotForgotten { error, .. }
			| Self::FailuresNotForgotten { error, .. } => error.kind(),
			Self::Halted { reason, .. } => reason.error_kind(),
			Self::RecordNotWritten { error, .. } | Self::UnreadPlan { error, .. } => error.kind(),
		}
	}

	/// What it says is wrong, as the pass's problems classify it.
	fn cause(&self) -> SyncProblemCause {
		match self {
			Self::Scan(error) => scan_cause(error),
			Self::Rules(error) => rule_cause(error),
			Self::NotRecorded(error) => error.cause(),
			Self::MismatchesNotForgotten { error, .. }
			| Self::FailuresNotForgotten { error, .. } => of_pass(error),
			Self::Halted { cause, .. }
			| Self::RecordNotWritten { cause, .. }
			| Self::UnreadPlan { cause, .. } => *cause,
		}
	}
}

impl From<FailureLine> for Error {
	fn from(line: FailureLine) -> Self {
		Self::worded(line.kind(), line)
	}
}

/// A write of what a pass learned about its paths that the pair's store refused, with the store's
/// own answer as its source: the failure the pass reports for it, as one of the pair as a whole. Its
/// message is the line the pass reports it by.
#[derive(Debug, thiserror::Error)]
pub(in crate::sync_engine) enum NotRecorded {
	/// The failure streak of `rel_path` was not extended.
	#[error("{rel_path}: recording the failure count failed: {error}")]
	FailureCount {
		rel_path: String,
		#[source]
		error: rusqlite::Error,
	},
	/// That the remote content of `rel_path` does not match its hash was not recorded.
	#[error(
		"{rel_path}: recording that its remote content does not match its hash failed: {error}"
	)]
	Mismatch {
		rel_path: String,
		#[source]
		error: rusqlite::Error,
	},
	/// The failure streaks of `paths` paths that landed were not cleared.
	#[error("clearing the failure count of {paths} applied path(s) failed: {error}")]
	ClearedFailures {
		paths: usize,
		#[source]
		error: rusqlite::Error,
	},
	/// The rows at and under the paths the pass found ignored were not dropped.
	#[error("untracking ignored paths: {error}")]
	Untracked {
		#[source]
		error: rusqlite::Error,
	},
	/// The ignored roots the next pass compares against were not recorded.
	#[error("recording the ignored paths: {error}")]
	IgnoredRoots {
		#[source]
		error: rusqlite::Error,
	},
}

impl NotRecorded {
	/// The store's own answer.
	pub(in crate::sync_engine) fn store_error(&self) -> &rusqlite::Error {
		match self {
			Self::FailureCount { error, .. }
			| Self::Mismatch { error, .. }
			| Self::ClearedFailures { error, .. }
			| Self::Untracked { error }
			| Self::IgnoredRoots { error } => error,
		}
	}

	/// What it is as a problem of the pair.
	pub(in crate::sync_engine) fn cause(&self) -> SyncProblemCause {
		of_database(self.store_error())
	}

	/// The path it names, `""` where it names none.
	fn rel_path(&self) -> &str {
		match self {
			Self::FailureCount { rel_path, .. } | Self::Mismatch { rel_path, .. } => rel_path,
			Self::ClearedFailures { .. } | Self::Untracked { .. } | Self::IgnoredRoots { .. } => "",
		}
	}

	/// The failure of `step` it is.
	pub(in crate::sync_engine) fn into_failure(self, step: SyncFailureStep) -> SyncFailure {
		let rel_path = self.rel_path().to_owned();
		SyncFailure::worded(rel_path, step, FailureLine::NotRecorded(self))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const ERROR: &str = "Error of kind IO: context: disk I/O error";

	fn disk_error() -> Error {
		Error::custom(ErrorKind::IO, "disk I/O error")
	}

	fn at(rel_path: &str, step: SyncFailureStep) -> SyncFailure {
		SyncFailure::new(
			rel_path,
			step,
			SyncProblemCause::Unknown,
			Arc::new(disk_error()),
		)
	}

	/// A failure reads as the line its pass reported it by when its failures were text.
	#[test]
	fn a_failure_reads_as_the_line_its_pass_reported_it_by() {
		let cases = [
			(
				at("a.txt", SyncFailureStep::Upload),
				format!("a.txt: {ERROR}"),
			),
			(at("", SyncFailureStep::ReadPlan), ERROR.to_owned()),
			(
				at("up.txt", SyncFailureStep::RecordWritten),
				format!("up.txt: {ERROR}"),
			),
			(
				at("", SyncFailureStep::DriveLock),
				format!("failed to acquire the drive lock: {ERROR}"),
			),
			(
				at("", SyncFailureStep::RecordOutcome),
				format!("recording this pass's path outcomes: {ERROR}"),
			),
			(
				at("", SyncFailureStep::UntrackIgnored),
				format!("untracking ignored paths: {ERROR}"),
			),
			(at("", SyncFailureStep::FirstPass), ERROR.to_owned()),
			(
				at("", SyncFailureStep::Restore),
				format!("the held deletions were not restored, since {ERROR}; they stay held"),
			),
			(at("", SyncFailureStep::EndRestore), ERROR.to_owned()),
			(
				at("c.txt", SyncFailureStep::RecordConflict),
				format!("c.txt: {ERROR}"),
			),
			(at("", SyncFailureStep::Pass), ERROR.to_owned()),
			(at("", SyncFailureStep::Watch), ERROR.to_owned()),
			(at("", SyncFailureStep::ProtectedLinks), ERROR.to_owned()),
		];
		for (failure, line) in cases {
			assert_eq!(failure.to_string(), line, "{:?}", failure.step);
		}
	}

	/// A failure the pass words itself reads as its words, and its error is of the kind of what went
	/// wrong and says them too.
	#[test]
	fn a_failure_the_pass_words_itself_reads_as_its_words() {
		let cases = [
			(
				SyncFailureStep::ForgetMismatch,
				FailureLine::MismatchesNotForgotten {
					count: 2,
					error: disk_error(),
				},
				format!("forgetting the hash mismatch of 2 remote file(s) failed: {ERROR}"),
			),
			(
				SyncFailureStep::ForgetFailures,
				FailureLine::FailuresNotForgotten {
					count: 3,
					error: disk_error(),
				},
				format!("forgetting the failure count of 3 path(s) failed: {ERROR}"),
			),
		];
		for (step, line, reads) in cases {
			let failure = SyncFailure::worded(String::new(), step, line);
			assert_eq!(failure.to_string(), reads);
			assert_eq!(failure.step, step);
			assert_eq!(failure.cause, of_pass(&disk_error()));
			assert_eq!(failure.error.kind(), ErrorKind::IO);
			assert_eq!(failure.error.inner_message(), Some(reads));
		}
	}

	fn api_error(code: &str) -> Error {
		filen_types::error::ResponseError::ApiError {
			message: None,
			code: Some(code.into()),
		}
		.into()
	}

	/// The error of a failure the pass words itself downcasts to what went wrong, and keeps the
	/// server's code of an error it holds.
	#[test]
	fn a_failure_the_pass_words_itself_downcasts_to_what_went_wrong() {
		let forgotten = SyncFailure::worded(
			String::new(),
			SyncFailureStep::ForgetFailures,
			FailureLine::FailuresNotForgotten {
				count: 1,
				error: api_error("internal_error"),
			},
		);
		assert_eq!(
			forgotten.error.server_code().as_deref(),
			Some("internal_error")
		);
		let full = || {
			rusqlite::Error::SqliteFailure(
				rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
				None,
			)
		};
		let not_recorded =
			NotRecorded::Untracked { error: full() }.into_failure(SyncFailureStep::UntrackIgnored);
		assert!(not_recorded.error.downcast_ref::<NotRecorded>().is_some());
		assert_eq!(
			not_recorded
				.error
				.downcast_ref::<rusqlite::Error>()
				.and_then(rusqlite::Error::sqlite_error_code),
			Some(rusqlite::ErrorCode::DiskFull)
		);
		assert_eq!(not_recorded.cause, SyncProblemCause::DeviceFull);
	}

	/// A pass that halted fails at the action that ran into the condition, with an error of the
	/// kind the condition names that reads as the condition's line and holds the action's own error,
	/// server code and all.
	#[test]
	fn a_halt_reads_as_its_line_and_holds_the_actions_error() {
		let halted = SyncFailure::worded(
			"a.txt".to_owned(),
			SyncFailureStep::Upload,
			FailureLine::Halted {
				reason: HaltReason::RemoteStorageFull,
				cause: SyncProblemCause::AccountFull,
				error: Some(Arc::new(api_error("max_storage_reached"))),
			},
		);
		let line = "the account's storage is full: no further uploads were started this pass";
		assert_eq!(halted.to_string(), line);
		assert_eq!(halted.cause, SyncProblemCause::AccountFull);
		assert_eq!(
			halted.error.kind(),
			HaltReason::RemoteStorageFull.error_kind()
		);
		assert_eq!(halted.error.inner_message().as_deref(), Some(line));
		assert_eq!(
			halted.error.server_code().as_deref(),
			Some("max_storage_reached")
		);

		let before_any_action = SyncFailure::worded(
			"big.bin".to_owned(),
			SyncFailureStep::Download,
			FailureLine::Halted {
				reason: HaltReason::LocalStorageFull,
				cause: SyncProblemCause::DeviceFull,
				error: None,
			},
		);
		assert_eq!(
			before_any_action.to_string(),
			"the local disk is full: no further downloads were started this pass"
		);
		assert_eq!(before_any_action.error.kind(), ErrorKind::IO);
		assert!(
			std::error::Error::source(before_any_action.error.as_ref())
				.and_then(std::error::Error::source)
				.is_none()
		);
	}

	/// A failure that stopped its pass at the store, reworded as what stopped it, reads as those
	/// words, keeps where it failed and why, and holds the error it had.
	#[test]
	fn a_store_failure_reworded_keeps_where_it_failed_and_its_error() {
		let stopped = SyncFailure::new(
			"a.txt",
			SyncFailureStep::RecordWritten,
			SyncProblemCause::DeviceFull,
			Arc::new(api_error("internal_error")),
		);
		let cases = [
			(
				stopped.reworded(|cause, error| FailureLine::RecordNotWritten { cause, error }),
				"a record of work already done could not be written",
			),
			(
				stopped.reworded(|cause, error| FailureLine::UnreadPlan { cause, error }),
				"the plan this pass staged could not be read",
			),
		];
		for (failure, reads) in cases {
			assert_eq!(failure.to_string(), reads);
			assert_eq!(
				(failure.rel_path.as_str(), failure.step, failure.cause),
				(
					"a.txt",
					SyncFailureStep::RecordWritten,
					SyncProblemCause::DeviceFull
				)
			);
			assert_eq!(failure.error.kind(), stopped.error.kind());
			assert_eq!(failure.error.inner_message().as_deref(), Some(reads));
			assert_eq!(
				failure.error.server_code().as_deref(),
				Some("internal_error"),
				"{reads}"
			);
		}
	}
}
