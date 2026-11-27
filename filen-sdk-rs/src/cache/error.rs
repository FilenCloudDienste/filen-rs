use crate::{
	ErrorKind,
	error::FilenSdkError,
	io::{RemoteDirectory, RemoteFile},
};

/// A remote file from the SDK could not be converted into its cacheable form (e.g. metadata decrypt
/// failure). The original `file` is retained so the caller can log or inspect the offending record.
#[derive(Debug)]
pub struct FileCacheableConversionFailed {
	pub file: RemoteFile,
	pub error: FilenSdkError,
}

/// A remote directory from the SDK could not be converted into its cacheable form. The original `dir`
/// is retained so the caller can log or inspect the offending record.
#[derive(Debug)]
pub struct DirCacheableConversionFailed {
	pub dir: RemoteDirectory,
	pub error: FilenSdkError,
}

#[derive(Debug)]
pub struct DB {
	pub error: rusqlite::Error,
	pub context: String,
}

#[derive(Debug)]
pub enum CacheError {
	FileCacheableConversion(FileCacheableConversionFailed),
	DirCacheableConversion(DirCacheableConversionFailed),
	DB(DB),
	/// A `CacheEvent` could not be encoded into its durable rkyv blob for the `events` table.
	Serialization(String),
	/// A per-sync-root [`SyncRootCallback`](crate::cache::SyncRootCallback) panicked during dispatch; the
	/// panic was caught so other roots/events still apply. The string is the root uuid + panic payload.
	SyncRootCallbackPanic(String),
	/// An `AddSyncRoot` uuid is DEFINITIVELY not a reachable directory (the server reported
	/// not-found, or the directory is in the trash), so the root was NOT added — and any stale
	/// subtree a prior session cached under it has been wiped. `message` is the underlying SDK error,
	/// or says the directory is in the trash. Re-issue `add_sync_root` with a valid uuid; retrying
	/// the same one is pointless until the directory is restored.
	InvalidSyncRoot {
		uuid: uuid::Uuid,
		message: String,
	},
	/// An `AddSyncRoot` uuid could not be validated because the check itself failed
	/// (network/server trouble, NOT a not-found), so the root was NOT added. `error` is the
	/// underlying SDK error, also this error's `source()`; the registration error that carries
	/// this one takes its kind ([`ErrorKind::Reqwest`] for a server that could not be reached).
	/// Retry the same uuid once connectivity recovers.
	SyncRootUnavailable {
		uuid: uuid::Uuid,
		error: FilenSdkError,
	},
	/// A resync could not list the registered sync root `uuid` because the listing needs more
	/// memory than the client can grant ([`ErrorKind::InsufficientMemory`]), so the root stays as
	/// it was cached (unpopulated if it was never listed) and the resync does not converge.
	/// `error` is the underlying SDK error, also this error's `source()`. The worker does not
	/// retry it on a timer, since a listing of the same subtree fails the same way: the next
	/// resync trigger tries it again, and surfaces this error again if it is refused again. The
	/// resync stays pending, so every batch of socket events the worker applies is such a
	/// trigger, as are a sync-root registration, an event gap, a gap-check and a restart.
	SyncRootListingRefused {
		uuid: uuid::Uuid,
		error: FilenSdkError,
	},
	/// A resync could not stage its listing because the storage the cache database lives in is
	/// full (SQLite answered `SQLITE_FULL`), so nothing it listed is applied and the resync does not
	/// converge. The worker does not retry it on a timer, since staging the same listing needs the
	/// same room: like [`Self::SyncRootListingRefused`], the next resync trigger tries it again,
	/// and surfaces this error again if the storage is still full. On the web the database lives in
	/// OPFS, whose VFS answers a write the origin's storage quota refuses (`QuotaExceededError`)
	/// with `SQLITE_FULL`, so an exhausted quota is reported the same way.
	ResyncStorageFull(DB),
}

impl CacheError {
	pub(crate) fn file_cacheable_conversion(file: RemoteFile, error: FilenSdkError) -> Self {
		Self::FileCacheableConversion(FileCacheableConversionFailed { file, error })
	}

	pub(crate) fn dir_cacheable_conversion(dir: RemoteDirectory, error: FilenSdkError) -> Self {
		Self::DirCacheableConversion(DirCacheableConversionFailed { dir, error })
	}

	pub(crate) fn db(error: rusqlite::Error, context: String) -> Self {
		Self::DB(DB { error, context })
	}

	/// A failed write to the resync stage: [`Self::ResyncStorageFull`] when the database's storage
	/// is full, [`Self::DB`] otherwise.
	pub(crate) fn stage_write(error: rusqlite::Error, context: String) -> Self {
		if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
			Self::ResyncStorageFull(DB { error, context })
		} else {
			Self::db(error, context)
		}
	}

	pub(crate) fn serialization(error: impl ToString) -> Self {
		Self::Serialization(error.to_string())
	}

	pub(crate) fn sync_root_callback_panic(message: String) -> Self {
		Self::SyncRootCallbackPanic(message)
	}

	pub(crate) fn invalid_sync_root(uuid: uuid::Uuid, message: String) -> Self {
		Self::InvalidSyncRoot { uuid, message }
	}

	pub(crate) fn sync_root_unavailable(uuid: uuid::Uuid, error: FilenSdkError) -> Self {
		Self::SyncRootUnavailable { uuid, error }
	}

	pub(crate) fn sync_root_listing_refused(uuid: uuid::Uuid, error: FilenSdkError) -> Self {
		Self::SyncRootListingRefused { uuid, error }
	}

	/// The kind of the [`FilenSdkError`] that rejecting a sync-root registration with this error
	/// carries: the underlying error's own kind when the check could not be made, so a server
	/// that could not be reached reads as [`ErrorKind::Reqwest`] like any other request, and
	/// [`ErrorKind::InvalidState`] for every other refusal.
	pub(crate) fn registration_kind(&self) -> ErrorKind {
		match self {
			Self::SyncRootUnavailable { error, .. }
			| Self::SyncRootListingRefused { error, .. } => error.kind(),
			Self::FileCacheableConversion(_)
			| Self::DirCacheableConversion(_)
			| Self::DB(_)
			| Self::ResyncStorageFull(_)
			| Self::Serialization(_)
			| Self::SyncRootCallbackPanic(_)
			| Self::InvalidSyncRoot { .. } => ErrorKind::InvalidState,
		}
	}
}

impl std::fmt::Display for CacheError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::FileCacheableConversion(e) => {
				write!(
					f,
					"failed to convert a remote file into a cacheable form: {}",
					e.error
				)
			}
			Self::DirCacheableConversion(e) => {
				write!(
					f,
					"failed to convert a remote dir into a cacheable form: {}",
					e.error
				)
			}
			Self::DB(db) => write!(f, "cache database error ({}): {}", db.context, db.error),
			Self::ResyncStorageFull(db) => write!(
				f,
				"the resync listing could not be staged, the cache database's storage is full ({}): {}",
				db.context, db.error
			),
			Self::Serialization(msg) => write!(f, "event serialization error: {msg}"),
			Self::SyncRootCallbackPanic(msg) => write!(f, "sync-root callback panicked: {msg}"),
			Self::InvalidSyncRoot { uuid, message } => {
				write!(f, "invalid sync root {uuid}: {message}")
			}
			Self::SyncRootUnavailable { uuid, error } => {
				write!(f, "sync root {uuid} could not be validated: {error}")
			}
			Self::SyncRootListingRefused { uuid, error } => {
				write!(f, "sync root {uuid} could not be listed: {error}")
			}
		}
	}
}

impl std::error::Error for CacheError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		match self {
			Self::DB(db) | Self::ResyncStorageFull(db) => Some(&db.error),
			Self::FileCacheableConversion(e) => Some(&e.error),
			Self::DirCacheableConversion(e) => Some(&e.error),
			Self::SyncRootUnavailable { error, .. }
			| Self::SyncRootListingRefused { error, .. } => Some(error),
			Self::Serialization(_)
			| Self::SyncRootCallbackPanic(_)
			| Self::InvalidSyncRoot { .. } => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `CacheError` is `Display` + `Error`, so consumers get `.to_string()` and an error `source()` chain
	/// instead of being forced to `{:?}` / pattern-match.
	#[test]
	fn display_and_source_are_wired() {
		let db = CacheError::db(
			rusqlite::Error::QueryReturnedNoRows,
			"while testing".to_string(),
		);
		assert!(
			db.to_string().contains("while testing"),
			"Display carries the context: {db}"
		);
		assert!(
			std::error::Error::source(&db).is_some(),
			"DB exposes its rusqlite source"
		);

		let ser = CacheError::serialization("boom");
		assert!(ser.to_string().contains("boom"));
		assert!(
			std::error::Error::source(&ser).is_none(),
			"Serialization has no underlying source"
		);
	}

	/// A registration refused because the check could not be made takes the kind of the check's
	/// own error; a root that is gone, and every other refusal, stays `InvalidState`.
	#[test]
	fn a_refused_registration_takes_the_kind_of_its_failed_check_alone() {
		let uuid = uuid::Uuid::from_u128(5);
		let unavailable = CacheError::sync_root_unavailable(
			uuid,
			FilenSdkError::custom(ErrorKind::Reqwest, "error sending request"),
		);
		assert_eq!(unavailable.registration_kind(), ErrorKind::Reqwest);
		assert_eq!(
			unavailable.to_string(),
			format!(
				"sync root {uuid} could not be validated: Error of kind Reqwest: context: error sending request"
			)
		);
		assert!(
			std::error::Error::source(&unavailable).is_some(),
			"the failed check is the source"
		);

		let gone = CacheError::invalid_sync_root(uuid, "the directory is in the trash".to_owned());
		assert_eq!(gone.registration_kind(), ErrorKind::InvalidState);
		assert_eq!(
			CacheError::serialization("boom").registration_kind(),
			ErrorKind::InvalidState
		);
	}

	/// A sync root whose listing was refused for memory names the root and keeps the refusal as its
	/// source, with the refusal's kind.
	#[test]
	fn a_listing_refused_for_memory_names_its_root_and_keeps_the_refusal() {
		let uuid = uuid::Uuid::from_u128(7);
		let refused = CacheError::sync_root_listing_refused(
			uuid,
			FilenSdkError::custom(ErrorKind::InsufficientMemory, "response too large"),
		);
		assert_eq!(
			refused.to_string(),
			format!(
				"sync root {uuid} could not be listed: Error of kind InsufficientMemory: context: response too large"
			)
		);
		assert_eq!(refused.registration_kind(), ErrorKind::InsufficientMemory);
		let source = std::error::Error::source(&refused)
			.and_then(|source| source.downcast_ref::<FilenSdkError>())
			.expect("the refusal is the source");
		assert_eq!(source.kind(), ErrorKind::InsufficientMemory);
	}

	/// A stage write that found the storage full is told apart from any other failed write, and
	/// keeps the SQLite error as its source.
	#[test]
	fn a_stage_write_into_full_storage_is_told_apart_from_other_failures() {
		let full = CacheError::stage_write(
			rusqlite::Error::SqliteFailure(
				rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
				None,
			),
			"staging".to_owned(),
		);
		assert_eq!(
			full.to_string(),
			"the resync listing could not be staged, the cache database's storage is full \
			 (staging): Error code 13: database or disk is full"
		);
		assert_eq!(full.registration_kind(), ErrorKind::InvalidState);
		let source = std::error::Error::source(&full)
			.and_then(|source| source.downcast_ref::<rusqlite::Error>())
			.expect("the SQLite error is the source");
		assert_eq!(
			source.sqlite_error_code(),
			Some(rusqlite::ErrorCode::DiskFull)
		);

		let other =
			CacheError::stage_write(rusqlite::Error::QueryReturnedNoRows, "staging".to_owned());
		assert!(matches!(other, CacheError::DB(_)), "{other:?}");
	}
}
