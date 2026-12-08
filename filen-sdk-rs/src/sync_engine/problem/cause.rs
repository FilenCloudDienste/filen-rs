//! Which [`SyncProblemCause`] an error is, read from its types and never from its text.

use std::{io, sync::Arc};

use filen_types::error::ResponseError;

use super::SyncProblemCause;
use crate::{
	Error, ErrorKind,
	cache::CacheError,
	sync_engine::{
		apply::{Refusal, links, pass_halt},
		engine::{CaughtPanic, RemoteNotConverged},
		outcome::HaltReason,
		plan::SyncAction,
	},
};

/// What an action does to the local tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
	Read,
	Write,
}

impl Access {
	fn of(action: &SyncAction) -> Self {
		match action {
			SyncAction::CreateLocalDir { .. }
			| SyncAction::DownloadFile { .. }
			| SyncAction::DeleteLocal { .. }
			| SyncAction::MoveLocal { .. } => Self::Write,
			SyncAction::CreateRemoteDir { .. }
			| SyncAction::UploadFile { .. }
			| SyncAction::TrashRemote { .. }
			| SyncAction::MoveRemote { .. }
			| SyncAction::Conflict { .. }
			| SyncAction::AdoptBaseline { .. } => Self::Read,
		}
	}
}

/// Whose OS error codes an [`io::Error`] carries: the same numbers mean other things elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Os {
	Windows,
	Other,
}

impl Os {
	pub(super) const HERE: Self = if cfg!(windows) {
		Self::Windows
	} else {
		Self::Other
	};
}

/// The cause of `error`, the failure of `action`. `halt` is the condition the pass found it to halt
/// on, if any: whether a server's failure is an outage is for the pass to say, which saw whether
/// the server answered anything else. `failed_twice` says the path failed the two passes before
/// this one too: a file that changed under its transfer once is not yet one that keeps changing.
pub(in crate::sync_engine) fn of_action(
	error: &Error,
	action: &SyncAction,
	halt: Option<HaltReason>,
	failed_twice: bool,
) -> SyncProblemCause {
	if let Some(halt) = halt {
		return of_halt(halt, error);
	}
	match of_error(error, Access::of(action)) {
		SyncProblemCause::FileChanging if !failed_twice => SyncProblemCause::Unknown,
		cause => cause,
	}
}

/// The cause of `error`, which failed a pass outright.
pub(in crate::sync_engine) fn of_pass(error: &Error) -> SyncProblemCause {
	if let Some(cause) = of_connection(error) {
		return cause;
	}
	match of_error(error, Access::Read) {
		SyncProblemCause::FileChanging => SyncProblemCause::Unknown,
		cause => cause,
	}
}

/// The cause of `error`, which the drive lock could not be taken for.
pub(in crate::sync_engine) fn of_lock(error: &Error) -> SyncProblemCause {
	of_connection(error).unwrap_or(SyncProblemCause::DriveBusy)
}

/// The cause of `error`, a read of the local tree that failed.
pub(in crate::sync_engine) fn of_read(error: &io::Error) -> SyncProblemCause {
	of_io(error, Access::Read, Os::HERE).unwrap_or(SyncProblemCause::Unknown)
}

/// The cause of `error`, a failed call on the engine's own database.
pub(in crate::sync_engine) fn of_database(error: &rusqlite::Error) -> SyncProblemCause {
	if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
		SyncProblemCause::DeviceFull
	} else {
		SyncProblemCause::Internal
	}
}

/// The cause of a pass halted on `halt` by `error`.
fn of_halt(halt: HaltReason, error: &Error) -> SyncProblemCause {
	match halt {
		HaltReason::LocalStorageFull => SyncProblemCause::DeviceFull,
		HaltReason::RemoteStorageFull => SyncProblemCause::AccountFull,
		HaltReason::RemoteUnavailable if certificate_rejected(error) => {
			SyncProblemCause::CertificateRejected
		}
		HaltReason::RemoteUnavailable => SyncProblemCause::ServerUnreachable,
		HaltReason::Unauthenticated => SyncProblemCause::SignedOut,
	}
}

/// The cause of `error` where it stopped more than one request: a side out of room, or a server out
/// of reach or refusing the session.
fn of_connection(error: &Error) -> Option<SyncProblemCause> {
	if certificate_rejected(error) {
		return Some(SyncProblemCause::CertificateRejected);
	}
	if let Some(halt) = pass_halt(error) {
		return Some(of_halt(halt, error));
	}
	// A failure the cache hands on may keep the kind of the transport's error without the error. One
	// that has it was asked above, and is an answer.
	let transport = links(error).any(|link| link.downcast_ref::<reqwest::Error>().is_some());
	(!transport && error.kind().reached_no_server()).then_some(SyncProblemCause::ServerUnreachable)
}

fn certificate_rejected(error: &Error) -> bool {
	links(error)
		.filter_map(sdk_error)
		.any(|error| error.kind() == ErrorKind::TlsVerification)
}

/// The cause of `error`, by the first of its links that says one. Whatever is under a network or
/// server error is the server's, so a permission error there is not the local file's.
fn of_error(error: &Error, access: Access) -> SyncProblemCause {
	let mut io_cause = None;
	for link in links(error) {
		if let Some(cause) = of_link(link) {
			return cause;
		}
		// Asked last: an IO error may wrap the server's error, which says more.
		if let Some(io) = link.downcast_ref::<io::Error>() {
			io_cause = io_cause.or_else(|| of_io(io, access, Os::HERE));
		}
	}
	io_cause.unwrap_or(SyncProblemCause::Unknown)
}

/// The cause one link of an error chain says, if it does, other than an IO error.
fn of_link(link: &(dyn std::error::Error + 'static)) -> Option<SyncProblemCause> {
	if let Some(error) = sdk_error(link) {
		return of_kind(error.kind()).or_else(|| of_reason(error));
	}
	if let Some(database) = link.downcast_ref::<rusqlite::Error>() {
		return Some(of_database(database));
	}
	if let Some(CacheError::InvalidSyncRoot { .. }) = link.downcast_ref::<CacheError>() {
		return Some(SyncProblemCause::CloudFolderMissing);
	}
	(link.is::<reqwest::Error>() || link.is::<ResponseError>())
		.then_some(SyncProblemCause::ServerError)
}

/// The SDK error `link` is, if it is one.
fn sdk_error<'a>(link: &'a (dyn std::error::Error + 'static)) -> Option<&'a Error> {
	link.downcast_ref::<Error>()
		.or_else(|| link.downcast_ref::<Arc<Error>>().map(AsRef::as_ref))
}

/// The cause `error` says by what types its message (see [`Error::typed`]), if anything does: that is
/// no link of its own.
fn of_reason(error: &Error) -> Option<SyncProblemCause> {
	if let Some(refusal) = error.downcast_ref::<Refusal>() {
		return Some(of_refusal(refusal));
	}
	if error.downcast_ref::<CaughtPanic>().is_some() {
		return Some(SyncProblemCause::Internal);
	}
	error
		.downcast_ref::<RemoteNotConverged>()
		.map(|_| SyncProblemCause::CloudLoading)
}

/// The cause an SDK error's kind says, if it does. `Internal` says none: it is also the kind of what
/// the engine decided against, and of what nothing has typed.
fn of_kind(kind: ErrorKind) -> Option<SyncProblemCause> {
	match kind {
		ErrorKind::TlsVerification => Some(SyncProblemCause::CertificateRejected),
		ErrorKind::Unauthenticated => Some(SyncProblemCause::SignedOut),
		ErrorKind::MaxStorageReached => Some(SyncProblemCause::AccountFull),
		// What the lock fails with when it gives up, and nothing else.
		ErrorKind::LockLost | ErrorKind::RetryFailed => Some(SyncProblemCause::DriveBusy),
		ErrorKind::FileChangedDuringSync => Some(SyncProblemCause::FileChanging),
		ErrorKind::InvalidName => Some(SyncProblemCause::NameNotAllowed),
		ErrorKind::ContentHashMismatch => Some(SyncProblemCause::ContentMismatch),
		ErrorKind::Server
		| ErrorKind::Reqwest
		| ErrorKind::Response
		| ErrorKind::ChunkTooLarge
		| ErrorKind::FolderNotFound
		| ErrorKind::FileNotFound
		| ErrorKind::FileChunkNotFound => Some(SyncProblemCause::ServerError),
		ErrorKind::Conversion
		| ErrorKind::IO
		| ErrorKind::InvalidState
		| ErrorKind::InvalidType
		| ErrorKind::ImageError
		| ErrorKind::MetadataWasNotDecrypted
		| ErrorKind::Cancelled
		| ErrorKind::HeifError
		| ErrorKind::BadRecoveryKey
		| ErrorKind::Internal
		| ErrorKind::InsufficientMemory
		| ErrorKind::Walk
		| ErrorKind::WrongPassword
		| ErrorKind::EmailOrPasswordWrong
		| ErrorKind::Enter2fa
		| ErrorKind::Wrong2fa
		| ErrorKind::StaleState
		| ErrorKind::MissingStableUuid
		| ErrorKind::ArchiveCorrupt
		| ErrorKind::ArchiveUnsupported
		| ErrorKind::ArchiveTooLarge
		| ErrorKind::ArchiveWorkerDied
		| ErrorKind::ArchivePasswordRequired
		| ErrorKind::ArchiveWrongPassword
		| ErrorKind::ArchiveSolidSkipExceeded
		| ErrorKind::CacheStorageUnavailable => None,
	}
}

fn of_refusal(refusal: &Refusal) -> SyncProblemCause {
	match refusal {
		Refusal::OutsideRoot(_) => SyncProblemCause::OutsideLink,
		Refusal::UnsafePath(_)
		| Refusal::IntoLegacyTrash(_)
		| Refusal::IntoAccountData(_)
		| Refusal::NoAsideName(_)
		| Refusal::UnderFailedDir(_)
		| Refusal::MergedIntoLegacyTrash(_)
		| Refusal::UnderLegacyTrash(_)
		| Refusal::TrashOfOwnWrite(_)
		| Refusal::QuarantineOfOwnWrite(_)
		| Refusal::RenameOntoExisting { .. }
		| Refusal::CreateParentMissing
		| Refusal::UploadParentMissing
		| Refusal::MoveParentMissing => SyncProblemCause::Unknown,
	}
}

/// The cause of `error`, met by `access` to the local tree, with the error codes of `os`.
pub(super) fn of_io(error: &io::Error, access: Access, os: Os) -> Option<SyncProblemCause> {
	// winerror.h
	const ERROR_ACCESS_DENIED: i32 = 5;
	const ERROR_SHARING_VIOLATION: i32 = 32;
	const ERROR_LOCK_VIOLATION: i32 = 33;
	let code = match os {
		Os::Windows => error.raw_os_error(),
		Os::Other => None,
	};
	if let Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) = code {
		return Some(SyncProblemCause::FileInUse);
	}
	match error.kind() {
		kind if kind == io::ErrorKind::PermissionDenied || code == Some(ERROR_ACCESS_DENIED) => {
			Some(match (os, access) {
				// Windows denies a write to a file another program has open as well.
				(Os::Windows, Access::Write) => SyncProblemCause::WriteRefused,
				(Os::Windows, Access::Read) | (Os::Other, Access::Read | Access::Write) => {
					SyncProblemCause::AccessDenied
				}
			})
		}
		io::ErrorKind::ReadOnlyFilesystem => Some(SyncProblemCause::ReadOnlyDisk),
		io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => {
			Some(SyncProblemCause::DeviceFull)
		}
		_ => None,
	}
}
