use std::{
	cmp::Reverse,
	collections::HashSet,
	path::{Path, PathBuf},
	sync::{Arc, Mutex, RwLock},
	time::{Duration, Instant},
};

use chrono::DateTime;
use filen_sdk_rs::{
	ErrorKind,
	auth::Client,
	error::Error as SdkError,
	fs::{
		HasName, HasUUID,
		categories::{DirType, Normal},
		dir::{RemoteDirectory, meta::DirectoryMetaChanges},
		file::{
			FileBuilderOptionalName, RemoteFile, meta::FileMetaChanges, traits::HasRemoteFileInfo,
		},
	},
};
use filen_types::{
	api::v3::bulk::MAX_READ_ITEMS,
	fs::{ParentUuid, StableUuid, Uuid},
};
use futures::StreamExt;
use rusqlite::{Connection, OptionalExtension};
use tracing::debug;

/// How many reconcile probes (`reconcile_missing_subdirs` / `reconcile_missing_trashed`) run
/// concurrently. Small: these fire on enumeration paths that gate a listing.
const RECONCILE_PROBE_CONCURRENCY: usize = 8;

/// How many missing trashed files [`probe_missing_trashed_files`] looks up at once: one chunk,
/// whose lookups all start together and are all answered before the next chunk starts.
///
/// The lookups go through the request batcher, which sends the first call for an idle key alone
/// and the calls that join the window it opens as one `v3/bulk/file/stable` request of up to
/// [`MAX_READ_ITEMS`] items. A chunk of that many normally costs two requests: its lead call
/// alone and the rest as one bulk request. The batcher also sends calls alone, though: when the
/// bulk request is refused with a whole-request code (`rate_limited` among them), when the server
/// lacks the bulk endpoint or turns its items away, when its answer does not match its items,
/// when batching is off (a zero window) or the calling task has no lane. Then every lookup in
/// flight is a `v3/file/stable` request of its own, queued behind the client's request
/// concurrency limit, and one chunk at a time bounds those to this many per chunk. A bulk request
/// that fails outright (a transport error, a timeout, a whole-request `internal_error`) is not
/// sent alone: every lookup that joined it fails with its error, and only the lead call can be
/// answered. Either way, a chunk whose unanswered lookups outnumber its answered ones ends the
/// probe (see [`probe_missing_trashed_files`]).
///
/// What this costs is time under the listing barrier, which every browse listing and live event
/// queues on and the relist holds for the whole probe: the chunks run one after another, so an
/// emptied trash of N files holds it for about N / [`MAX_READ_ITEMS`] bulk round trips, where
/// chunks in flight side by side would divide that wait and multiply the fallback's requests in
/// flight alike. One chunk is the trade taken, because trashes of thousands of files are rare;
/// when dirs are missing too, their probes take several round trips of their own alongside.
const TRASH_FILE_PROBE_WIDTH: usize = MAX_READ_ITEMS;

/// How recently a parent's listing must have run for `update_and_query_child` to reuse it
/// instead of relisting. Short on purpose: it exists to coalesce the per-child relists of a
/// reimport burst, not to serve stale listings.
const ADOPT_RELIST_TTL_MS: i64 = 10_000;

/// How recently the recents or trash listing must have run for
/// [`FilenMobileCacheState::update_recents_if_stale`] / [`FilenMobileCacheState::update_trash_if_stale`]
/// to reuse it instead of re-fetching.
///
/// Same value as [`ADOPT_RELIST_TTL_MS`] and for the same reason: it exists to coalesce the
/// repeated asks of ONE presentation, not to serve stale listings. What it can cost is how
/// quickly those two views pick up a change the live socket did not already apply.
const LISTING_TTL: Duration = Duration::from_millis(ADOPT_RELIST_TTL_MS as u64);

/// Above this many missing rows, probing each is abandoned and the fresh listing is trusted
/// as-is (the pre-probe behaviour): hundreds of rows vanishing at once is a genuine bulk
/// delete or emptied trash, and a per-row round-trip storm would gate every presentation of
/// the container — with a killed run making no durable progress and repeating the storm.
///
/// `reconcile_missing_trashed` applies it to DIRS only, and differently: it probes the
/// newest-trashed dirs up to the cap and SPARES the remainder, so repeated presentations
/// converge — a bulk restore must never read as an emptied trash. Its files have no cap: they
/// are probed by stable id in chunks of [`TRASH_FILE_PROBE_WIDTH`], one chunk after another,
/// each normally sent as its lead call alone plus one `v3/bulk/file/stable` request. So an
/// emptied trash normally resolves in one relist, at about two requests per
/// [`MAX_READ_ITEMS`] files; a chunk most of whose lookups get no definitive answer ends the
/// probe, and the files not yet asked about are spared until the next relist.
const RECONCILE_PROBE_CAP: usize = 64;

/// Whether `stamp` was last set within `ttl`.
fn stamped_within(stamp: &RwLock<Option<Instant>>, ttl: Duration) -> bool {
	stamp
		.read()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
		.is_some_and(|at| at.elapsed() < ttl)
}

use crate::{
	CacheError,
	abort::{FfiAbortSignal, check_not_aborted, with_abort},
	auth::{AuthCacheState, FilenMobileCacheState, lock_conn},
	ffi::{
		CreateFileResponse, DirWithPathResponse, DownloadResponse, FfiFile, FfiId, FfiObject,
		FileWithPathResponse, ItemType, ObjectWithPathResponse, ParsedFfiId, PathFfiId,
		QueryChildrenResponse, QueryNonDirChildrenResponse, SearchQueryArgs,
		SearchQueryResponseEntry, UploadFileInfo,
	},
	local::{STABLE_PREFIX, addressed_stable_uuid, resolve_uuid_or_stable},
	sql::{
		self, DBDecryptedFileMeta, DBDirExt, DBDirObject, DBDirTrait, DBFileMeta, DBItemTrait,
		dir::DBDir,
		error::OptionalExtensionSQL,
		file::DBFile,
		item::RawDBItem,
		object::{DBNonRootObject, DBObject},
	},
	sync::UpdateItemsInPath,
	traits::{ProgressCallback, SearchUpdateCallback},
};

// yes this should be done with macros
// no I didn't have time
#[filen_macros::create_uniffi_wrapper]
impl FilenMobileCacheState {
	pub async fn update_roots_info(&self) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async |auth_state| auth_state.update_roots_info().await)
			.await
	}

	pub async fn update_dir_children(&self, path: FfiId) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.update_dir_children(&path).await
		})
		.await
	}

	pub async fn update_recents(&self) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| auth_state.update_recents().await)
			.await
	}

	pub async fn update_trash(&self) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| auth_state.update_trash().await)
			.await
	}

	/// [`Self::update_recents`], skipped when one ran within [`LISTING_TTL`].
	///
	/// What a RE-PRESENTATION wants. The listing is a full download plus a decrypt of every item,
	/// and it sat unconditionally at the top of the working-set `enumerateChanges`, which the
	/// system re-invokes once per PAGE — so one diff paid for it several times over, for rows the
	/// diff does not even read (the working-set predicate and the change feed key off
	/// `change_seq`, never `is_recent`).
	///
	/// Its own entry point rather than a throttle bolted onto [`Self::update_recents`], because
	/// the two callers mean different things: a caller that has just changed the drive and wants
	/// the listing to reflect it must still be able to say so.
	pub async fn update_recents_if_stale(&self) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			if stamped_within(&auth_state.last_recents_update, LISTING_TTL) {
				return Ok(());
			}
			auth_state.update_recents().await
		})
		.await
	}

	/// [`Self::update_trash`], skipped when one ran within [`LISTING_TTL`]. See
	/// [`Self::update_recents_if_stale`]; the trash listing additionally probes the cached
	/// trashed rows it no longer contains, on every presentation of the trash view: every such
	/// file, in chunks of [`TRASH_FILE_PROBE_WIDTH`] that the request batcher normally sends as
	/// about two requests each (one chunk at a time, stopping at a chunk most of whose lookups
	/// get no definitive answer), and up to [`RECONCILE_PROBE_CAP`] such dirs, one request each.
	pub async fn update_trash_if_stale(&self) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			if stamped_within(&auth_state.last_trash_update, LISTING_TTL) {
				return Ok(());
			}
			auth_state.update_trash().await
		})
		.await
	}

	/// Search the subtree rooted at `root_id` (the documents-provider root id, i.e. the drive-root
	/// uuid) via the live cache-search engine. Returns the current page immediately; `on_update`
	/// fires as the on-demand resync converges so the caller can re-query.
	pub async fn query_search(
		&self,
		root_id: String,
		args: SearchQueryArgs,
		on_update: Arc<dyn SearchUpdateCallback>,
	) -> Result<Vec<SearchQueryResponseEntry>, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.query_search(root_id, args, on_update).await
		})
		.await
	}

	pub async fn update_and_query_dir_children(
		&self,
		path: FfiId,
		order_by: Option<String>,
	) -> Result<Option<QueryChildrenResponse>, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.update_and_query_dir_children(path, order_by)
				.await
		})
		.await
	}

	pub async fn update_and_query_dir_children_page(
		&self,
		path: FfiId,
		order_by: Option<String>,
		offset: u32,
		limit: u32,
		refresh: bool,
	) -> Result<Option<QueryChildrenResponse>, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.update_and_query_dir_children_page(path, order_by, offset, limit, refresh)
				.await
		})
		.await
	}

	pub async fn update_and_query_recents(
		&self,
		order_by: Option<String>,
	) -> Result<QueryNonDirChildrenResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.update_and_query_recents(order_by).await
		})
		.await
	}

	/// Downloads the file if the cached copy is not the server's, and returns its local path. A
	/// file whose content does not hash to the BLAKE3 its metadata declares fails with
	/// [`CacheError::ContentHashMismatch`] and leaves the cached copy as it was.
	pub async fn download_file_if_changed_by_path(
		&self,
		file_path: FfiId,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<String, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.download_file_if_changed_by_path(file_path, progress_callback)
				.await
		})
		.await
	}

	/// Downloads the file if the cached copy is not the server's, and returns its local path. A
	/// file whose content does not hash to the BLAKE3 its metadata declares fails with
	/// [`CacheError::ContentHashMismatch`] and leaves the cached copy as it was.
	pub async fn download_file_if_changed_by_uuid(
		&self,
		uuid: String,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<String, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.download_file_if_changed_by_uuid(uuid, progress_callback)
				.await
		})
		.await
	}

	/// Downloads the file if the cached copy is not the server's, and hands back both the local
	/// path and the item it belongs to.
	///
	/// Same work as [`FilenMobileCacheState::download_file_if_changed_by_path`], which returns the
	/// path alone; a replicated provider has to answer with the item as well, and re-querying it
	/// separately would race the download it just did. A file whose content does not hash to the
	/// BLAKE3 its metadata declares fails with [`CacheError::ContentHashMismatch`] and leaves the
	/// cached copy as it was.
	pub async fn download_file_if_changed_with_item(
		&self,
		id: FfiId,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
		abort: Option<Arc<FfiAbortSignal>>,
	) -> Result<DownloadResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.download_file_if_changed_with_item(id, progress_callback, abort)
				.await
		})
		.await
	}

	/// Replaces a file's content with the bytes at `os_path`, and hands back what it became.
	///
	/// The provider's `modifyItem(contents:)`: the new bytes arrive as a file the caller owns
	/// rather than as something already in this cache, which is the one thing
	/// [`FilenMobileCacheState::upload_file_if_changed`] cannot take. Bytes identical to the
	/// server's are not re-uploaded, but the item still comes back — the question asked was what
	/// the file now is.
	///
	/// A failed upload leaves the bytes in the cache and the edit marked, for
	/// [`FilenMobileCacheState::retry_pending_uploads`] to deliver later.
	///
	/// `abort` cancels the upload, and only the upload: the bytes are already in the slot and the
	/// edit already marked by then, and cancelling means "stop working now", never "undo the
	/// edit". So an aborted call leaves exactly what a dropped connection leaves — marker set,
	/// bytes in the slot, [`CacheError::Aborted`] — and the drain delivers it later.
	pub async fn modify_file_content(
		&self,
		id: FfiId,
		os_path: String,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
		abort: Option<Arc<FfiAbortSignal>>,
	) -> Result<FileWithPathResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.modify_file_content(id, os_path, progress_callback, abort)
				.await
		})
		.await
	}

	/// The item an id names, refreshed from the server first.
	///
	/// `None` means it is gone — the server does not have it and neither do we any more, which is
	/// the provider's `.noSuchItem`. Only a not-found from the server means that: every other
	/// failure is reported as itself, so a connectivity problem never reads as a deletion.
	///
	/// The identifiers are provider-oriented, and so is that answer — with one exception, a BARE
	/// uuid. That form names a directory, and a uuid is the one question the server takes, so an
	/// unknown one is asked about once before it may read as a deletion: a directory this cache has
	/// never listed is not a directory that does not exist. Every other unknown id returns
	/// `Ok(None)` without going near the network. There is nothing to ask the server about —
	/// `stable/<id>` is a namespace only this cache hands out, and the row that would translate it
	/// into something the server knows is exactly what is missing. A path-form id against a cold
	/// cache lands the same way: the walk stops at the first name it has never listed.
	pub async fn update_and_query_item(&self, id: FfiId) -> Result<Option<FfiObject>, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.update_and_query_item(id).await
		})
		.await
	}

	/// The child `name` names under `parent`, refreshed from the server — `None` when the fresh
	/// listing has no such child. This is the match step a reimport needs: the system re-creates
	/// every cached item with `.mayAlreadyExist`, and the provider must ADOPT the existing server
	/// item for that (parent, name) instead of re-uploading whatever bytes this replica holds —
	/// an upload silently replaces the server head, rolling back edits made elsewhere.
	pub async fn update_and_query_child(
		&self,
		parent: FfiId,
		name: String,
	) -> Result<Option<FfiObject>, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.update_and_query_child(parent, name).await
		})
		.await
	}

	/// The BLAKE3 hash of the file at `os_path`, streamed off the blocking pool. The server
	/// stamps every uploaded file with the BLAKE3 of its plaintext bytes
	/// ([`FfiFileMeta::hash`](crate::ffi::FfiFileMeta)), so this is how a provider compares a
	/// local copy against a server head — the reimport adopt path — without moving any bytes.
	pub async fn blake3_hash_file(&self, os_path: String) -> Result<Vec<u8>, CacheError> {
		crate::env::get_runtime()
			.spawn_blocking(move || -> Result<Vec<u8>, CacheError> {
				let file = std::fs::File::open(&os_path)?;
				let mut hasher = blake3::Hasher::new();
				std::io::copy(&mut std::io::BufReader::new(file), &mut hasher)?;
				Ok(hasher.finalize().as_bytes().to_vec())
			})
			.await
			.map_err(|e| CacheError::io(format!("hashing task failed: {e}")))?
	}

	/// Retries every local edit that has not reached the server yet.
	///
	/// A failed upload leaves the edit marked in the cache, so it survives the extension being
	/// torn down. Nothing drains those markers on its own — call this when the provider or the app
	/// starts up, and after regaining connectivity. Returns how many uploads succeeded.
	pub async fn retry_pending_uploads(&self) -> Result<u32, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.retry_pending_uploads().await
		})
		.await
	}

	pub async fn upload_file_if_changed(
		&self,
		path: FfiId,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<bool, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.upload_file_if_changed(path, progress_callback)
				.await
		})
		.await
	}

	pub async fn upload_new_file(
		&self,
		os_path: String,
		parent_path: FfiId,
		info: UploadFileInfo,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<FileWithPathResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.upload_new_file(os_path, parent_path, info, progress_callback, None)
				.await
		})
		.await
	}

	/// [`FilenMobileCacheState::upload_new_file`], cancellable.
	///
	/// A sibling rather than a parameter on the original, whose signature the shipped Android
	/// bindings call. Aborting gives up on the upload, which may leave chunks on the server that
	/// belong to no file — those the server collects — and never leaves a row here: nothing is
	/// written until the upload has actually produced a file.
	pub async fn upload_new_file_abortable(
		&self,
		os_path: String,
		parent_path: FfiId,
		info: UploadFileInfo,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
		abort: Option<Arc<FfiAbortSignal>>,
	) -> Result<FileWithPathResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.upload_new_file(os_path, parent_path, info, progress_callback, abort)
				.await
		})
		.await
	}

	pub async fn create_empty_file(
		&self,
		parent_path: FfiId,
		name: String,
		mime: Option<String>,
	) -> Result<CreateFileResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.create_empty_file(parent_path, name, mime).await
		})
		.await
	}

	pub async fn create_dir(
		&self,
		parent_path: FfiId,
		name: String,
		created: Option<i64>,
	) -> Result<DirWithPathResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.create_dir(parent_path, name, created).await
		})
		.await
	}

	pub async fn trash_item(&self, path: FfiId) -> Result<ObjectWithPathResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| auth_state.trash_item(path).await)
			.await
	}

	pub async fn restore_item(
		&self,
		uuid: &str,
		to: Option<FfiId>,
	) -> Result<ObjectWithPathResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.restore_item(uuid, to).await
		})
		.await
	}

	pub async fn move_item(
		&self,
		item: FfiId,
		new_parent: FfiId,
	) -> Result<ObjectWithPathResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.move_item(item, new_parent).await
		})
		.await
	}

	pub async fn rename_item(
		&self,
		item: FfiId,
		new_name: String,
	) -> Result<Option<ObjectWithPathResponse>, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.rename_item(item, new_name).await
		})
		.await
	}

	pub async fn clear_local_cache(&self, item: FfiId) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.clear_local_cache(item).await
		})
		.await
	}

	pub async fn clear_local_cache_by_uuid(&self, uuid: &str) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.clear_local_cache_by_uuid(uuid).await
		})
		.await
	}

	pub async fn delete_item(&self, item: FfiId) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| auth_state.delete_item(item).await)
			.await
	}

	pub async fn set_favorite_rank(
		&self,
		item: FfiId,
		favorite_rank: i64,
	) -> Result<ObjectWithPathResponse, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.set_favorite_rank(item, favorite_rank).await
		})
		.await
	}
}

/// Rust-only: nothing here is exported over UniFFI.
impl FilenMobileCacheState {
	/// Gives up delivering the edit the cache holds for the file `id`: its pending-upload marker
	/// is dropped, so [`Self::retry_pending_uploads`] no longer uploads the bytes in its slot.
	///
	/// For a caller that keeps the edit elsewhere: a files-on-demand provider whose local file,
	/// the edit's own copy, was kept aside as a new file because the server got a newer version
	/// meanwhile. Draining that slot would upload the older edit over the newer version. An id
	/// that names no file the cache holds has nothing to drop.
	pub async fn drop_pending_upload(&self, id: FfiId) -> Result<(), CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.drop_pending_upload(&id).await
		})
		.await
	}

	/// Uploads the bytes at `os_path` as a new version of the file `id`, for a caller whose own
	/// file is the edit's copy (a files-on-demand provider, whose user edits the file in place)
	/// and that hashed it as `expect` while no writer had it open.
	///
	/// The bytes go through the file's cache slot as [`Self::modify_file_content`]'s do, and the
	/// edit is marked while they are on their way, but the cache keeps no edit of its own: once
	/// this returns, uploaded, refused or failed, the file has no pending-upload marker, so
	/// [`Self::retry_pending_uploads`] never uploads a copy the caller's file has since moved past.
	/// Only a call dropped before it returns leaves its marker, for the caller to resolve with
	/// [`Self::drop_pending_upload`] or [`Self::copy_pending_upload`]. The marker goes on before
	/// the bytes are copied in, whole or not at all: a call dropped in between leaves it over
	/// the slot's earlier content, or no slot, which [`Self::copy_pending_upload`] finds nothing to
	/// copy from, the caller's own file still holding the edit.
	///
	/// A copy that does not hash to `expect` was taken while the file was being written, and is
	/// never uploaded: [`CheckedUpload::Changed`]. It is removed from the slot, so the cache then
	/// holds no copy of the file and downloads it again when it is next read.
	pub async fn upload_checked_version(
		&self,
		id: FfiId,
		os_path: String,
		expect: [u8; 32],
	) -> Result<CheckedUpload, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state
				.upload_checked_version(&id, &os_path, expect)
				.await
		})
		.await
	}

	/// The stable ids of the files whose edits have not reached the server, as `stable/<uuid>`
	/// ids: those [`Self::retry_pending_uploads`] would upload.
	pub async fn pending_upload_ids(&self) -> Result<Vec<FfiId>, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			Ok(sql::select_pending_uploads(&auth_state.conn())?
				.into_iter()
				.map(|stable_uuid| FfiId(format!("{STABLE_PREFIX}{stable_uuid}")))
				.collect())
		})
		.await
	}

	/// Copies the edit the cache holds for the file `id`, the bytes in its slot that have not
	/// reached the server, to the new file `dest`, which must not exist yet; the marker stays, for
	/// the caller to drop once the copy is where it keeps it.
	///
	/// For a caller that left an edit marked and can no longer tell whether its own copy holds
	/// it. A file with nothing outstanding, or whose slot holds what the server has, has nothing
	/// to copy ([`PendingCopy::Nothing`]): its marker is dropped, as the drain drops it. A slot the
	/// cache cannot find while a re-minted copy of it may still be on disk keeps its marker and
	/// fails.
	pub async fn copy_pending_upload(
		&self,
		id: FfiId,
		dest: PathBuf,
	) -> Result<PendingCopy, CacheError> {
		self.async_execute_authed_owned(async move |auth_state| {
			auth_state.copy_pending_upload(&id, &dest).await
		})
		.await
	}
}

/// What [`FilenMobileCacheState::upload_checked_version`] did.
#[derive(Debug, Clone)]
pub enum CheckedUpload {
	/// The bytes are the file's new version on the server, or were its content already: the file
	/// as it now is. Boxed, as the other variant holds nothing.
	Uploaded(Box<FfiFile>),
	/// The copy taken did not hash to the hash given: nothing was uploaded.
	Changed,
}

/// What [`FilenMobileCacheState::copy_pending_upload`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingCopy {
	/// The edit's bytes are at the destination, and the marker still stands.
	Copied,
	/// There was no edit to copy, and no marker stands.
	Nothing,
}

impl AuthCacheState {
	pub(crate) async fn update_roots_info(&self) -> Result<(), CacheError> {
		debug!(
			"Updating roots info for client: {}",
			self.client.root().uuid()
		);
		let resp = self.client.get_user_info().await?;
		let conn = self.conn();
		sql::update_root(&conn, self.client.root().uuid(), &resp)?;
		Ok(())
	}

	pub(crate) async fn update_dir_children(&self, path: &FfiId) -> Result<(), CacheError> {
		debug!("Updating directory children for path: {}", path.0);
		// `stable/<id>` names ONE row: resolve it row-direct (see `resolve_stable_object`),
		// exactly as the destructive and byte-serving operations already do. The display-path
		// walk this replaces re-validated every ANCESTOR with a round trip of its own —
		// `get_dir` per cached component — on every presentation of the folder, warm or cold,
		// because the enumerator hands back a nil sync anchor and re-presentation is its only
		// refresh channel. Depth D cost D+1 requests; this costs 2.
		//
		// The authoritative not-found the walk produced survives: `resolve_stable_object`
		// refreshes the container through its own `get_dir`, and only a typed `FolderNotFound`
		// (via `forget_item`) resolves to `None` — which raises the same `DoesNotExist` the
		// `Partial` arm below does, i.e. `.noSuchItem` on iOS. The one case `forget_item` keeps
		// is a container sheltering an unsent edit; the relist below then fails as a remote
		// error, which is right — those bytes exist nowhere else, and `.noSuchItem` would have
		// the system delete the folder holding them.
		let mut dir: DBDirObject = if path.0.starts_with(STABLE_PREFIX) {
			self.resolve_stable_object(path).await?.try_into()?
		} else {
			let path = self.canonicalize_id(path)?;
			let path_id = path.as_path()?;
			match self.update_items_in_path(&path_id).await? {
				UpdateItemsInPath::Complete(dbobject) => dbobject.try_into()?,
				// Same reasoning as `resolve_file_to_download`'s Partial arm: the walk
				// REACHED the server and the path stopped resolving, so the directory is
				// gone rather than unreachable (a transport failure propagates as its own
				// error above). A remote error here read as `.serverUnreachable` on iOS,
				// and since the enumerator's existence probe is a local cache read, every
				// enumeration of a remotely-deleted directory took this path and retried
				// instead of learning `.noSuchItem`.
				UpdateItemsInPath::Partial(_, _) => {
					return Err(CacheError::DoesNotExist(
						format!("Path {} no longer resolves to an item", path_id.full_path).into(),
					));
				}
			}
		};
		self.inner_update_dir(&mut dir).await?;
		Ok(())
	}

	pub(crate) async fn update_recents(&self) -> Result<(), CacheError> {
		let (dirs, files) = self
			.client
			.list_recents(None::<&fn(u64, Option<u64>)>)
			.await?;
		debug!("Updating recents with {dirs:?} dirs and {files:?} files");
		sql::update_recents(&mut self.conn(), dirs, files)?;
		self.last_recents_update
			.write()
			.unwrap()
			.replace(Instant::now());
		Ok(())
	}

	pub(crate) async fn update_trash(&self) -> Result<(), CacheError> {
		// Held across fetch AND apply — see `AuthCacheState::listing_barrier`.
		let _listing = self.listing_barrier.read().await;
		let (dirs, files) = self
			.client
			.list_trash(None::<&fn(u64, Option<u64>)>)
			.await?;
		debug!("Updating trash with {dirs:?} dirs and {files:?} files");
		// A cached trashed item absent from the fresh trash listing was either RESTORED on
		// another device or permanently deleted. The sweep treats absence as deletion — an
		// authoritative tombstone for a file that may be alive and well under its restored
		// parent. Disambiguate first: an item the server still knows is upserted under its live
		// parent (the restore lands immediately), a definitive not-found is left for the sweep,
		// and an unverifiable one is spared this round.
		let spare =
			reconcile_missing_trashed(self.conn_mutex(), self.client.as_ref(), &dirs, &files)
				.await?;
		sql::update_trashed_items(&mut self.conn(), dirs, files, &spare)?;
		self.last_trash_update
			.write()
			.unwrap()
			.replace(Instant::now());
		Ok(())
	}

	pub(crate) async fn update_and_query_dir_children(
		&self,
		path: FfiId,
		order_by: Option<String>,
	) -> Result<Option<QueryChildrenResponse>, CacheError> {
		debug!(
			"Updating and querying directory children for path: {}",
			path.0
		);
		self.update_dir_children(&path).await?;
		self.query_dir_children(&path, order_by)
	}

	/// One page of a directory's children. `refresh` gates the server relist — Filen's dir
	/// listing has no server-side cursor, so a paging enumerator relists once on its first
	/// page and serves the rest from the cache the relist just wrote.
	pub(crate) async fn update_and_query_dir_children_page(
		&self,
		path: FfiId,
		order_by: Option<String>,
		offset: u32,
		limit: u32,
		refresh: bool,
	) -> Result<Option<QueryChildrenResponse>, CacheError> {
		debug!(
			"Updating and querying directory children page for path: {} (offset {offset}, limit {limit}, refresh {refresh})",
			path.0
		);
		if refresh {
			self.update_dir_children(&path).await?;
		}
		self.query_dir_children_page(&path, order_by, offset, limit)
	}

	pub(crate) async fn update_and_query_recents(
		&self,
		order_by: Option<String>,
	) -> Result<QueryNonDirChildrenResponse, CacheError> {
		debug!("Updating and querying recents with order by: {order_by:?}");
		self.update_recents().await?;
		self.query_recents(order_by)
	}

	/// The file an id names, as the cache held it before this call and as the server has it now —
	/// the shared front half of the download calls.
	///
	/// [`ToDownload::Unreachable`] when the server could not be reached at all to ask about a file
	/// the cache already holds a row for; see [`AuthCacheState::cached_copy_offline`].
	async fn resolve_file_to_download(&self, id: &FfiId) -> Result<ToDownload, CacheError> {
		// Identity-form (`stable/`) ids resolve row-direct (see `resolve_stable_object`):
		// serving bytes through a rebuilt display path can hand out a same-named sibling's
		// content.
		if id.0.starts_with(STABLE_PREFIX) {
			let old_file = match self.select_object_by_id(id)? {
				Some(DBObject::File(file)) => Some(file),
				_ => None,
			};
			// What `resolve_stable_object` does for a row the cache holds, with the server's
			// failure kept apart from its answer.
			if let Some(cached) = old_file {
				let _listing = self.listing_barrier.read().await;
				return match self.refresh_file_reaching(cached.clone()).await? {
					Ok(Some(DBObject::File(file))) => {
						Ok(ToDownload::Fresh(Some(Box::new(cached)), file))
					}
					Ok(None) => Err(CacheError::DoesNotExist(
						format!("No item found for id: {id}").into(),
					)),
					Ok(Some(_)) => Err(CacheError::remote(format!(
						"Id {id} does not point to a file"
					))),
					Err(e) => Ok(ToDownload::Unreachable(cached, Box::new(e))),
				};
			}
			return match self.resolve_stable_object(id).await? {
				DBObject::File(file) => Ok(ToDownload::Fresh(None, file)),
				_ => Err(CacheError::remote(format!(
					"Id {id} does not point to a file"
				))),
			};
		}
		let file_path = self.canonicalize_id(id)?;
		let path_values = file_path.as_path()?;
		let old_file = match sql::select_object_at_path(&self.conn(), &path_values)? {
			Some(DBObject::File(file)) => Some(file),
			Some(_) => None,
			None => None,
		};

		match self.update_items_in_path(&path_values).await? {
			UpdateItemsInPath::Complete(DBObject::File(file)) => {
				Ok(ToDownload::Fresh(old_file.map(Box::new), file))
			}
			// The walk reached the server and the path stops resolving before the file: the item
			// is GONE, not unreachable (a transport failure propagates as its own error above).
			// Reporting this as a remote error read as `.serverUnreachable` on iOS, and the
			// system retried the doomed download forever instead of learning `.noSuchItem`.
			UpdateItemsInPath::Partial(_, _) => Err(CacheError::DoesNotExist(
				format!(
					"Path {} no longer resolves to an item",
					path_values.full_path
				)
				.into(),
			)),
			UpdateItemsInPath::Complete(_) => Err(CacheError::remote(format!(
				"Path {} does not point to a file",
				path_values.full_path
			))),
		}
	}

	pub(crate) async fn download_file_if_changed_by_path(
		&self,
		file_path: FfiId,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<String, CacheError> {
		debug!("Downloading file to path: {}", file_path.0);
		match self.resolve_file_to_download(&file_path).await? {
			ToDownload::Fresh(old_file, file) => {
				self.inner_download_file_if_changed(
					old_file.map(|f| *f),
					file,
					progress_callback,
					None,
				)
				.await
			}
			ToDownload::Unreachable(cached, e) => self
				.cached_copy_offline(&cached, e)
				.await
				.map(|(path, _)| path),
		}
	}

	pub(crate) async fn download_file_if_changed_with_item(
		&self,
		id: FfiId,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
		abort: Option<Arc<FfiAbortSignal>>,
	) -> Result<DownloadResponse, CacheError> {
		debug!("Downloading file with item at: {}", id.0);
		// Before the refresh below, which is already a server round trip: a call cancelled before
		// it started must not go near the network at all.
		check_not_aborted(abort.as_ref())?;
		let (old_file, file) = match self.resolve_file_to_download(&id).await? {
			ToDownload::Fresh(old_file, file) => (old_file.map(|f| *f), file),
			ToDownload::Unreachable(cached, e) => {
				let (path, file) = self.cached_copy_offline(&cached, e).await?;
				return Ok(DownloadResponse {
					path,
					file: file.into(),
				});
			}
		};
		let uuid = file.uuid;
		let path = self
			.inner_download_file_if_changed(old_file, file, progress_callback, abort)
			.await?;
		// Re-read rather than answer from the row we walked in with: a download that finds the
		// local bytes gone drops the pending-upload marker, and the item handed back must not
		// still claim an edit that is no longer outstanding.
		let file = DBFile::select(&self.conn(), uuid)
			.optional()?
			.ok_or_else(|| {
				CacheError::DoesNotExist(
					format!("No file with UUID {uuid} after downloading it").into(),
				)
			})?;
		Ok(DownloadResponse {
			path,
			file: file.into(),
		})
	}

	pub(crate) async fn download_file_if_changed_by_uuid(
		&self,
		uuid: String,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<String, CacheError> {
		debug!("Downloading file with UUID: {uuid}");
		let uuid = self.resolve_uuid_or_stable(&uuid)?;
		let file = DBFile::select(&self.conn(), uuid)
			.optional()?
			.ok_or_else(|| CacheError::remote(format!("No file found with UUID: {uuid}")))?;
		// unnecesssary clone but better than redownloading
		self.inner_download_file_if_changed(Some(file.clone()), file, progress_callback, None)
			.await
	}

	/// Sends a cached file's local bytes to the server as a new version of itself.
	///
	/// `None` means there was nothing to send — the server already holds these bytes — and any
	/// marker left by an earlier failed attempt has been dropped. The guard that comes back covers
	/// the uuid the file now lives under on disk, which nothing knows about until the caller
	/// writes its row; the sweep deletes exactly those, so it has to outlive that write.
	async fn upload_edited_file(
		&self,
		file: DBFile,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<Option<(RemoteFile, Option<tokio::sync::OwnedMutexGuard<()>>)>, CacheError> {
		let DBFileMeta::Decoded(meta) = &file.meta else {
			return Err(CacheError::remote(format!(
				"File {} does not have decoded metadata",
				file.uuid
			)));
		};
		// Held across the whole check-then-upload: io_upload_updated_file reads the cached copy
		// and then renames it away under the newly minted uuid, so without this a concurrent
		// clear or download of the same item interleaves with it.
		let local_file_guard = self.lock_local_file(file.uuid).await;
		if let Some(hash) = meta.hash {
			let local_hash = self.hash_local_file(file.uuid, Some(&meta.name)).await?;
			if local_hash == Some(hash.into()) {
				// Already on the server: clear any marker a previous failed attempt left, so a
				// drain does not keep retrying an edit that has since landed.
				sql::clear_pending_upload(&self.conn(), file.stable_uuid)?;
				return Ok(None);
			}
		}

		// Marked BEFORE the attempt, so an upload interrupted by the process dying is still known
		// to be outstanding. Cleared only once the bytes are on the server.
		sql::mark_pending_upload(
			&self.conn(),
			file.stable_uuid,
			chrono::Utc::now().timestamp_millis(),
		)?;

		let uploaded = self
			.upload_marked_edit(&file, meta, &local_file_guard, progress_callback)
			.await?;
		sql::clear_pending_upload(&self.conn(), file.stable_uuid)?;
		Ok(Some(uploaded))
	}

	/// Sends the bytes sitting in a file's cache slot to the server as a new version of it.
	///
	/// The tail both edit paths share, and it takes the guard because the caller must already
	/// hold it: these locks are not reentrant, and the path that copies external bytes in has to
	/// hold one lock across copy, hash check and upload alike. The file's pending marker must
	/// already be set for the same reason — from the moment the slot holds bytes the server does
	/// not have, that marker is the only record of them. Clearing it belongs to the caller, once
	/// the row it upserts says where those bytes now live.
	async fn upload_marked_edit(
		&self,
		file: &DBFile,
		meta: &DBDecryptedFileMeta,
		_local_file_guard: &tokio::sync::OwnedMutexGuard<()>,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<(RemoteFile, Option<tokio::sync::OwnedMutexGuard<()>>), CacheError> {
		Ok(self
			.io_upload_updated_file(
				file.uuid,
				meta.name.clone(),
				file.parent.try_into().map_err(|e| {
					CacheError::conversion(format!("Failed to convert parent UUID: {e}"))
				})?,
				meta.mime.clone(),
				progress_callback,
			)
			.await?)
	}

	/// The file a stable id names, as the cache currently holds it.
	fn select_file_by_stable(&self, stable_uuid: Uuid) -> Result<DBFile, CacheError> {
		let conn = self.conn();
		let item = RawDBItem::select_by_stable(&conn, stable_uuid)?.ok_or_else(|| {
			CacheError::DoesNotExist(format!("No item for stable id: {stable_uuid}").into())
		})?;
		DBFile::select(&conn, item.uuid).optional()?.ok_or_else(|| {
			CacheError::DoesNotExist(format!("No file for stable id: {stable_uuid}").into())
		})
	}

	/// The item an FFI id names, as the cache currently holds it — no server round-trip.
	///
	/// A `stable/<id>` is resolved straight to its row, rather than through the display path
	/// [`AuthCacheState::canonicalize_id`] would build from it: that id names one row, while a
	/// path names a place, and same-named siblings share a place. Every other id form describes a
	/// location and is walked as one.
	pub(crate) fn select_object_by_id(&self, id: &FfiId) -> Result<Option<DBObject>, CacheError> {
		let conn = self.conn();
		if id.0.starts_with(STABLE_PREFIX) {
			let uuid = resolve_uuid_or_stable(&conn, &id.0)?;
			return Ok(DBObject::select(&conn, uuid).optional()?);
		}
		sql::select_object_at_parsed_id(&conn, &id.as_parsed()?)
	}

	/// The file an FFI id names, as [`AuthCacheState::select_object_by_id`] resolves it:
	/// [`CacheError::Unsupported`] when the id names another kind of item, and
	/// [`CacheError::DoesNotExist`] when it names nothing the cache holds.
	pub(crate) fn select_file_by_id(&self, id: &FfiId) -> Result<DBFile, CacheError> {
		match self.select_object_by_id(id)? {
			Some(DBObject::File(file)) => Ok(file),
			Some(_) => Err(CacheError::Unsupported(
				format!("Id {id} does not point to a file").into(),
			)),
			None => Err(CacheError::DoesNotExist(
				format!("No item found for id: {id}").into(),
			)),
		}
	}

	/// Replaces a file's content with the bytes at `os_path` (see
	/// [`FilenMobileCacheState::modify_file_content`]).
	///
	/// The order below is the crash-safety contract, not a preference:
	/// take the item's lock once, mark the edit, only then let the bytes into the slot, and clear
	/// the marker only once a row records where they went. Between the marker and the upload, the
	/// bytes in the cache are the only copy of the user's edit, and the marker is what makes a
	/// drain retry them instead of a later cache probe silently concluding there was nothing to
	/// send.
	///
	/// Only the upload is abortable, and an abort there leaves the marker set and the new bytes in
	/// the slot — the same state a crash leaves, and the state the drain exists to resolve. The
	/// prefix that marks the edit and copies the bytes in is local and fast, and is not
	/// interruptible: cancelling a save must never mean reverting one.
	pub(crate) async fn modify_file_content(
		&self,
		id: FfiId,
		os_path: String,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
		abort: Option<Arc<FfiAbortSignal>>,
	) -> Result<FileWithPathResponse, CacheError> {
		debug!("Modifying content of {} with the bytes at {os_path}", id.0);
		// Ahead of the marker and the copy, so a call cancelled before it started leaves nothing
		// of itself behind at all.
		check_not_aborted(abort.as_ref())?;
		let mut file = self.select_file_by_id(&id)?;
		let DBFileMeta::Decoded(meta) = &file.meta else {
			return Err(CacheError::remote(format!(
				"File {} does not have decoded metadata",
				file.uuid
			)));
		};

		// One guard for the whole edit. The copy, the hash check and the upload that renames the
		// slot away under a freshly minted uuid all touch this item's cache slot, and these locks
		// are not reentrant — which is why the upload is handed this guard instead of taking one.
		let local_file_guard = self.lock_local_file(file.uuid).await;

		// Read under the lock, before the marker moves: an import that fails has to leave behind
		// exactly what it found, and what it found may be an edit an earlier attempt marked and
		// could not deliver.
		let was_pending = self.has_pending_upload(file.stable_uuid)?;
		// Marked BEFORE the bytes land, and this is the whole reason this cannot be a copy
		// followed by upload_file_if_changed: in between, the only copy of the edit would sit in a
		// directory the size sweep evicts without taking any lock, with nothing recording that the
		// server is missing it — a later drain would find no local file and drop the edit as
		// though it had been dealt with.
		sql::mark_pending_upload(
			&self.conn(),
			file.stable_uuid,
			chrono::Utc::now().timestamp_millis(),
		)?;

		if let Err(e) = self
			.io_import_cached_file(file.uuid, Some(&meta.name), Path::new(&os_path))
			.await
		{
			// The slot never took the new bytes, so this call left nothing outstanding. A marker
			// standing over content the server already has costs a drain a pointless upload of a
			// byte-identical file — hash-less legacy files cannot short-circuit it. The crash
			// window the marker exists for is untouched: a crash never reaches this line, which is
			// exactly why the marker goes on first.
			if !was_pending {
				sql::clear_pending_upload(&self.conn(), file.stable_uuid)?;
			}
			return Err(e.into());
		}

		// The caller may well be handing back bytes it never changed — a provider saves on close,
		// edited or not. Files stored before the server recorded hashes have nothing to compare
		// against, so they always upload: a spared upload is worth less than a delivered edit.
		let unchanged = match meta.hash {
			Some(hash) => {
				self.hash_local_file(file.uuid, Some(&meta.name)).await? == Some(hash.into())
			}
			None => false,
		};
		if unchanged {
			// Nothing to send, so nothing is outstanding. The item still comes back whole: the
			// question asked was what the file now is, and "unchanged" is an answer about bytes.
			sql::clear_pending_upload(&self.conn(), file.stable_uuid)?;
			// Carried into the row we hand back, which was read before the marker moved — the
			// caller must not be told an edit is outstanding when the database says otherwise.
			file.pending_upload_at = None;
			return Ok(FileWithPathResponse {
				file: file.into(),
				id,
			});
		}

		let (remote_file, _new_uuid_guard) = with_abort(
			abort.as_ref(),
			self.upload_marked_edit(&file, meta, &local_file_guard, progress_callback),
		)
		.await?;
		// An upload that failed or was aborted returns above with the marker still set and the
		// bytes still in the slot: that pair IS the record of an edit the server has not got, and
		// the drain is what resolves it.
		let mut file = DBFile::upsert_from_remote(&mut self.conn(), remote_file)?;
		// The upload renamed the slot under the uuid the server minted for this version, so the
		// bytes belong to the row as it now stands.
		self.record_materialised(file.uuid);
		sql::clear_pending_upload(&self.conn(), file.stable_uuid)?;
		// The upsert read the row while it was still marked — this edit HAS reached the server.
		file.pending_upload_at = None;
		Ok(FileWithPathResponse {
			file: file.into(),
			// The id the caller named it by still names it: a content edit re-mints the file's
			// uuid but moves nothing and renames nothing.
			id,
		})
	}

	/// The item an id names, refreshed from the server (see
	/// [`FilenMobileCacheState::update_and_query_item`]).
	pub(crate) async fn update_and_query_item(
		&self,
		id: FfiId,
	) -> Result<Option<FfiObject>, CacheError> {
		Ok(self.resolve_object_refreshed(&id).await?.map(Into::into))
	}

	/// The item an id names as a [`DBObject`], refreshed from the server — the body of
	/// [`Self::update_and_query_item`], reused row-direct by the id-addressed operations.
	pub(crate) async fn resolve_object_refreshed(
		&self,
		id: &FfiId,
	) -> Result<Option<DBObject>, CacheError> {
		debug!("Updating and querying item: {}", id.0);
		// Held across fetch AND apply — see `AuthCacheState::listing_barrier`. Every branch below
		// upserts a server snapshot unconditionally, and `upsert_item.sql` overwrites the row's
		// parent, name and trashed flag with it: a snapshot fetched before a `folderMove` and
		// written after it silently reverts the move. Unlike a listing, that revert does not heal
		// — relisting the directory refreshes its CHILDREN, and nothing re-lists its parent.
		let _listing = self.listing_barrier.read().await;
		// An id that resolves to no row of ours is usually one we retired: the providers only ever
		// ask about identifiers they learned from this cache, so it named an item that has since
		// been deleted (or it is garbage, which answers the same way). There is nothing to refresh
		// either — an id is not something the server can be asked about, only a uuid is, and the
		// row that would say which one is exactly what is missing.
		//
		// A BARE uuid is the exception, because it IS a uuid: the providers use that form for
		// directories, and a directory can be one we have never listed rather than one we retired.
		// A tracked file moved remotely into a fresh directory lands a row whose parent has none,
		// and the replica then asks about that parent by uuid — answering `None` there would
		// report a directory that plainly exists as deleted. So ask the server, once, and let only
		// its not-found stand as the deletion.
		let obj = match self.select_object_by_id(id)? {
			Some(obj) => obj,
			None => return self.resolve_unknown_id(id).await,
		};
		match obj {
			DBObject::File(file) => self.refresh_file(file).await,
			DBObject::Dir(dir) => self.refresh_dir(dir).await,
			// A root is not something the server retires or moves; keeping its usage figures
			// current is update_roots_info's job.
			DBObject::Root(root) => Ok(Some(DBObject::Root(root))),
		}
	}

	/// The one row an identity-form (`stable/`) id names, resolved ROW-DIRECT and refreshed from
	/// the server — never through a rebuilt display path. A path names a place, and same-named
	/// siblings share a place: the server permits exact-name collisions (the dedup hash is
	/// client-supplied), and a decrypted name can be empty or contain '/' — a display-path walk
	/// then lands the operation on the WRONG row (or fails the round-trip entirely). The
	/// id-addressed destructive and byte-serving operations resolve through this instead.
	async fn resolve_stable_object(&self, id: &FfiId) -> Result<DBObject, CacheError> {
		self.resolve_object_refreshed(id)
			.await?
			.ok_or_else(|| CacheError::DoesNotExist(format!("No item found for id: {id}").into()))
	}

	/// The item an unknown identity-form id names, learned from the server (see
	/// [`AuthCacheState::update_and_query_item`], the only caller).
	///
	/// Both identity namespaces are probed — a bare uuid AND `stable/<id>`. The iOS provider
	/// issues every identifier in the `stable/` form, and for a directory that stable id IS its
	/// uuid (only files carry a distinct one), so refusing to probe the prefixed form made the
	/// probe unreachable for every id that provider actually sends: an unknown parent answered
	/// `None`, which the provider must treat as an authoritative deletion. The dir probe comes
	/// first (the common case is a tracked file's never-listed parent); a stable id the server
	/// does not know as a dir is then asked as a file lineage. Only the path forms stay unprobed —
	/// they describe locations only this cache can translate. The item lands through the same
	/// upsert a refresh uses, which leaves it exactly as a listing would have — including a parent
	/// we may still know nothing about, and which the next query resolves the same way, one level
	/// per ask. An id a permanent delete retired is answered as gone without asking (see
	/// [`sql::is_permanently_deleted`]).
	async fn resolve_unknown_id(&self, id: &FfiId) -> Result<Option<DBObject>, CacheError> {
		let (addressed_stable, bare) = match id.0.strip_prefix(STABLE_PREFIX) {
			Some(rest) => (true, rest),
			None => (false, id.0.as_str()),
		};
		let Ok(uuid) = bare.parse::<Uuid>() else {
			return Ok(None);
		};
		// A permanent delete already settled it, for the deleted item and everything under it.
		// Asking again would cost a round trip per id and, for a descendant, get a wrong answer:
		// the server reports it as trashed though no trash listing holds it.
		let known_gone = {
			let conn = self.conn();
			sql::is_permanently_deleted(&conn, ItemType::Dir, uuid)?
				|| (addressed_stable && sql::is_permanently_deleted(&conn, ItemType::File, uuid)?)
		};
		if known_gone {
			debug!("{id} was permanently deleted; not asking the server");
			return Ok(None);
		}
		match self.client.get_dir(uuid).await {
			Ok(remote_dir) => {
				debug!("Learned unlisted dir {uuid} from the server");
				let dir = DBDir::upsert_from_remote(&mut self.conn(), remote_dir)?;
				return Ok(Some(DBObject::Dir(dir)));
			}
			// Not a directory the server knows — for the stable namespace that does not yet mean
			// gone: the id may name a file lineage, probed below.
			Err(e) if e.kind() == ErrorKind::FolderNotFound => {}
			// Every other failure is reported as itself: a connectivity problem must never read
			// as a deletion.
			Err(e) => return Err(e.into()),
		}
		if !addressed_stable {
			return Ok(None);
		}
		// Deserialization, not construction: the `stable/<id>` string is a value the foreign
		// caller previously received from this cache, arriving back through the FFI inside an
		// `FfiId` — the same boundary `StableUuid`'s uniffi lift sanctions, which cannot run here
		// because the id is embedded in a larger string.
		let stable_uuid: StableUuid =
			serde_json::from_value(serde_json::Value::String(bare.to_string()))
				.map_err(|e| CacheError::conversion(format!("invalid stable id in {id}: {e}")))?;
		let head = match self.client.get_file_by_stable_uuid(stable_uuid).await {
			Ok(head) => head,
			// The one answer that means gone: the server knows the id as neither dir nor file.
			Err(e) if e.kind() == ErrorKind::FileNotFound => return Ok(None),
			Err(e) => return Err(e.into()),
		};
		debug!("Learned unlisted file lineage {stable_uuid} from the server");
		let file = DBFile::upsert_from_remote(&mut self.conn(), head)?;
		Ok(Some(DBObject::File(file)))
	}

	/// The child `name` names under `parent` as of a fresh-enough listing of `parent` (see
	/// [`FilenMobileCacheState::update_and_query_child`]).
	///
	/// Row-direct, like every other id-addressed operation: the parent id resolves straight to
	/// its row (probing the server for an unknown one — a reimport typically runs against a
	/// FRESH cache, where a display-path build would throw instead of asking), and the child is
	/// selected by `(parent uuid, name)` rather than re-walking a rebuilt display path whose
	/// LIMIT-1 components land on same-named siblings.
	pub(crate) async fn update_and_query_child(
		&self,
		parent: FfiId,
		name: String,
	) -> Result<Option<FfiObject>, CacheError> {
		let Some(parent_obj) = self.resolve_object_refreshed(&parent).await? else {
			return Ok(None);
		};
		let mut parent_dir = DBDirObject::try_from(parent_obj).map_err(|e| {
			CacheError::remote(format!("Id {parent} does not point to a directory: {e}"))
		})?;
		// Skip the relist when one just ran: a reimport fires one create per cached child, and
		// relisting the same parent for each would be O(N²) network work — with every extra
		// relist another sweep window. A just-written listing is current enough for the adopt
		// decision, whose own hash comparison still guards content.
		let last_listed = match &parent_dir {
			DBDirObject::Dir(dir) => dir.last_listed,
			DBDirObject::Root(root) => root.last_listed,
		};
		if chrono::Utc::now().timestamp_millis() - last_listed > ADOPT_RELIST_TTL_MS {
			self.inner_update_dir(&mut parent_dir).await?;
		}
		Ok(sql::select_child_by_name(&self.conn(), parent_dir.uuid(), &name)?.map(Into::into))
	}

	/// The file behind a row, refreshed to its live head.
	///
	/// Asked by the stable id, not the uuid: a content edit made elsewhere re-mints the uuid, and
	/// a by-uuid question can only answer with the version this cache already holds (or with the
	/// short-lived trashed ghost a versioning-disabled edit leaves behind). By the whole-life id
	/// there is only ever one answer, and it is the head — so it is upserted unconditionally, and
	/// the stable tier lands it on this very row. A trashed head is still this item and comes back
	/// as one, carrying the parent a restore would put it back in.
	async fn refresh_file(&self, file: DBFile) -> Result<Option<DBObject>, CacheError> {
		self.refresh_file_reaching(file).await?.map_err(Into::into)
	}

	/// [`Self::refresh_file`], telling a server that could not be reached (the inner `Err`) apart
	/// from its answer.
	async fn refresh_file_reaching(
		&self,
		file: DBFile,
	) -> Result<Result<Option<DBObject>, filen_sdk_rs::error::Error>, CacheError> {
		let head = match self.client.get_file_by_stable_uuid(file.stable_uuid).await {
			Ok(head) => head,
			Err(e) if e.kind() == ErrorKind::FileNotFound => {
				return Ok(Ok(self.forget_item(DBObject::File(file)).await?));
			}
			Err(e) if is_unreachable(e.kind()) => return Ok(Err(e)),
			Err(e) => return Err(e.into()),
		};
		let file = DBFile::upsert_from_remote(&mut self.conn(), head)?;
		Ok(Ok(Some(DBObject::File(file))))
	}

	/// The cache's own copy of `file`, for when the server cannot be asked whether it is current
	/// (`unreachable` is that failure, returned if there is no copy to serve).
	///
	/// Served only from the slot named by the row's uuid: the server re-mints a file's uuid with
	/// every content edit, so those bytes are the version the cache last knew to be current, and
	/// no fresher one can have been seen without the server. Downloads and imports land in the
	/// slot by rename, so a slot that exists is complete. An unsent local edit is served too,
	/// exactly as the online path serves it. Online, nothing here runs: the server's answer
	/// always comes first.
	async fn cached_copy_offline(
		&self,
		file: &DBFile,
		unreachable: Box<filen_sdk_rs::error::Error>,
	) -> Result<(String, DBFile), CacheError> {
		// The same order as the online path: a re-minted slot is moved under the row's uuid
		// first, then the slot is read under the item's lock.
		self.rescue_reminted_slots().await;
		let _local_file_guard = self.lock_local_file(file.uuid).await;
		let Some(file) = DBFile::select(&self.conn(), file.uuid).optional()? else {
			return Err((*unreachable).into());
		};
		match cached_copy(&self.cache_dir, &file).await? {
			Some(path) => {
				debug!(
					"Server unreachable, serving the cached copy of {}",
					file.uuid
				);
				let path = path.into_os_string().into_string().map_err(|e| {
					CacheError::conversion(format!("Failed to convert path to string: {e:?}"))
				})?;
				Ok((path, file))
			}
			None => Err((*unreachable).into()),
		}
	}

	async fn refresh_dir(&self, dir: DBDir) -> Result<Option<DBObject>, CacheError> {
		let remote_dir = match self.client.get_dir(dir.uuid).await {
			Ok(remote_dir) => remote_dir,
			Err(e) if e.kind() == ErrorKind::FolderNotFound => {
				return self.forget_item(DBObject::Dir(dir)).await;
			}
			Err(e) => return Err(e.into()),
		};
		let dir = DBDir::upsert_from_remote(&mut self.conn(), remote_dir)?;
		Ok(Some(DBObject::Dir(dir)))
	}

	/// Drops an item the server says it no longer has, bytes first.
	///
	/// Same order as the tail of [`AuthCacheState::delete_item`], and for the same reason: the
	/// bytes go first, then the row. Those bytes are a copy of the server's own content, so
	/// dropping them along with the item is the point — the row delete that follows is what
	/// retires the id for every replica, and a slot left behind would be a cached copy of
	/// something nothing names any more.
	pub(crate) async fn forget_item(&self, obj: DBObject) -> Result<Option<DBObject>, CacheError> {
		// An edit that has not reached the server outranks the server's answer: those bytes exist
		// nowhere else, and a drain can still land them. Deleting the row here would take the only
		// copy with it. The item stays until the drain resolves it, one way or the other.
		let holds_unsent_bytes = match &obj {
			DBObject::File(file) => self.has_pending_upload(file.stable_uuid)?,
			// A directory has no bytes of its own, but its row cannot go alone: the delete cascades
			// to everything under it, markers included, so an unsent edit anywhere below it is just
			// as much a reason to keep the directory as its own would be.
			DBObject::Dir(dir) => sql::has_descendant_pending_upload(&self.conn(), dir.uuid)?,
			// Unreachable — the root is never refreshed through here — and it is not something the
			// server retires anyway.
			DBObject::Root(_) => false,
		};
		if holds_unsent_bytes {
			tracing::warn!(
				"Item {} is gone from the server but still holds an unuploaded edit, keeping it",
				obj.uuid()
			);
			return Ok(Some(obj));
		}
		debug!("Item {} is gone from the server, dropping it", obj.uuid());
		self.io_delete_local(obj.uuid()).await?;
		sql::delete_item(&mut self.conn(), obj.uuid())?;
		Ok(None)
	}

	pub(crate) async fn upload_file_if_changed(
		&self,
		path: FfiId,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
	) -> Result<bool, CacheError> {
		debug!("Uploading file at path: {}", path.0);
		// Read before canonicalization, which turns a stable id into a path and loses the fact
		// that the caller named a row rather than a location.
		let addressed_stable = addressed_stable_uuid(&path);
		let path = self.canonicalize_id(&path)?;
		let path_values = path.as_path()?;
		let (remote_file, _new_uuid_guard) = match self.update_items_in_path(&path_values).await? {
			UpdateItemsInPath::Complete(DBObject::File(file)) => {
				match self.upload_edited_file(file, progress_callback).await? {
					Some(uploaded) => uploaded,
					None => return Ok(false),
				}
			}
			UpdateItemsInPath::Complete(_) => {
				return Err(CacheError::remote(format!(
					"Path {} does not point to a file",
					path_values.full_path
				)));
			}
			// A stable id names an existing row, so there is nothing here to create: the path just
			// failed to resolve, because the name it was built from is a snapshot of a row the
			// server has since renamed, moved or dropped. Creating a file for it would upload the
			// EMPTY slot io_upload_new_file makes under that stale name, and the upsert's
			// `(parent, name)` tier would then merge that empty file onto the very row whose
			// unuploaded edit we were sent here to deliver — clearing its marker and reporting
			// success for bytes that were thrown away. Send the row's own bytes instead.
			UpdateItemsInPath::Partial(remaining, _)
				if remaining == path_values.name_or_uuid
					&& let Some(stable_uuid) = addressed_stable =>
			{
				let file = self.select_file_by_stable(stable_uuid)?;
				match self.upload_edited_file(file, progress_callback).await? {
					Some(uploaded) => uploaded,
					None => return Ok(false),
				}
			}
			UpdateItemsInPath::Partial(remaining, parent)
				if remaining == path_values.name_or_uuid =>
			{
				let mut builder = FileBuilderOptionalName::new(parent.uuid());
				builder.name(path_values.name_or_uuid)?;
				let (file, _, uuid_guard) = self.io_upload_new_file(builder).await?;
				(file, Some(uuid_guard))
			}
			UpdateItemsInPath::Partial(remaining, _) => {
				return Err(CacheError::remote(format!(
					"Path {} does not point to a file (remaining: {})",
					path_values.full_path, remaining
				)));
			}
		};

		let file = DBFile::upsert_from_remote(&mut self.conn(), remote_file)?;
		// Whichever branch got here left the bytes in this file's own cache slot: a new file's is
		// where `io_upload_new_file` created it, an edited one's is where the rename moved it under
		// the freshly minted uuid.
		self.record_materialised(file.uuid);
		Ok(true)
	}

	pub(crate) async fn upload_new_file(
		&self,
		os_path: String,
		parent_path: FfiId,
		info: UploadFileInfo,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
		abort: Option<Arc<FfiAbortSignal>>,
	) -> Result<FileWithPathResponse, CacheError> {
		check_not_aborted(abort.as_ref())?;
		let os_path = PathBuf::from(os_path);
		let name = info.name;
		let parent_path = self.canonicalize_id(&parent_path)?.into_owned();
		let out_path = parent_path.join(&name);
		debug!(
			"Creating file at path: {}, importing from {}",
			out_path.0,
			os_path.display()
		);
		let parent_pvs = parent_path.as_path()?;
		let parent = match self.update_items_in_path(&parent_pvs).await? {
			UpdateItemsInPath::Complete(DBObject::Dir(dir)) => DBDirObject::Dir(dir),
			UpdateItemsInPath::Complete(DBObject::Root(root)) => DBDirObject::Root(root),
			UpdateItemsInPath::Complete(DBObject::File(_)) => {
				return Err(CacheError::remote(format!(
					"Path {parent_path} points to a file"
				)));
			}
			UpdateItemsInPath::Partial(remaining, _) => {
				return Err(CacheError::remote(format!(
					"Path {parent_path} does not point to a directory (remaining: {remaining})"
				)));
			}
		};

		let mut builder = FileBuilderOptionalName::new(parent.uuid());
		builder.name(&name)?;
		if let Some(creation) = info.creation {
			builder.created(DateTime::from_timestamp_millis(creation).ok_or_else(|| {
				CacheError::conversion(format!(
					"Failed to convert creation timestamp {creation} to DateTime"
				))
			})?);
		}
		if let Some(modification) = info.modification {
			builder.modified(
				DateTime::from_timestamp_millis(modification).ok_or_else(|| {
					CacheError::conversion(format!(
						"Failed to convert modification timestamp {modification} to DateTime"
					))
				})?,
			);
		}
		if let Some(mime) = info.mime {
			builder.mime(mime);
		}

		// The row below is the first and only trace this call leaves, and it is written from what
		// the upload returned — so giving up on the upload cannot leave a row for a file that
		// never came into being. The bytes are the caller's own file, not a cache slot, so there
		// is nothing on disk here to leave half-done either.
		let (remote_file, _) = with_abort(
			abort.as_ref(),
			self.io_upload_file(os_path, builder, progress_callback),
		)
		.await?;

		let file = DBFile::upsert_from_remote(&mut self.conn(), remote_file)?;

		Ok(FileWithPathResponse {
			id: out_path,
			file: file.into(),
		})
	}

	pub(crate) async fn create_empty_file(
		&self,
		parent_path: FfiId,
		name: String,
		mime: Option<String>,
	) -> Result<CreateFileResponse, CacheError> {
		let parent_path = self.canonicalize_id(&parent_path)?.into_owned();
		let file_path = parent_path.join(&name);
		debug!("Creating empty file at path: {}", file_path.0);
		let parent_pvs = parent_path.as_path()?;
		let parent = match self.update_items_in_path(&parent_pvs).await? {
			UpdateItemsInPath::Complete(DBObject::Dir(dir)) => DBDirObject::Dir(dir),
			UpdateItemsInPath::Complete(DBObject::Root(root)) => DBDirObject::Root(root),
			UpdateItemsInPath::Complete(DBObject::File(_)) => {
				return Err(CacheError::remote(format!(
					"Path {parent_path} points to a file"
				)));
			}
			UpdateItemsInPath::Partial(remaining, _) => {
				return Err(CacheError::remote(format!(
					"Path {parent_path} does not point to a directory (remaining: {remaining})"
				)));
			}
		};

		let mut builder = FileBuilderOptionalName::new(parent.uuid());
		builder.name(&name)?;
		if let Some(mime) = mime {
			builder.mime(mime);
		}
		// Held until the row exists, so the sweep cannot mistake the new slot on disk for garbage.
		let (file, os_path, _uuid_guard) = self.io_upload_new_file(builder).await?;
		let file = DBFile::upsert_from_remote(&mut self.conn(), file)?;
		// The slot is the empty file the caller is about to write into, and it is in the cache
		// directory like any downloaded copy.
		self.record_materialised(file.uuid);
		Ok(CreateFileResponse {
			id: file_path,
			file: file.into(),
			path: os_path.into_os_string().into_string().map_err(|e| {
				CacheError::conversion(format!("Failed to convert path to string: {e:?}"))
			})?,
		})
	}

	pub(crate) async fn create_dir(
		&self,
		parent_path: FfiId,
		name: String,
		created: Option<i64>,
	) -> Result<DirWithPathResponse, CacheError> {
		let parent_path = self.canonicalize_id(&parent_path)?.into_owned();
		let dir_path = parent_path.join(&name);
		debug!("Creating directory at path: {}", dir_path.0);
		let path_values = parent_path.as_path()?;
		let parent = match self.update_items_in_path(&path_values).await? {
			UpdateItemsInPath::Complete(DBObject::Dir(dir)) => DBDirObject::Dir(dir),
			UpdateItemsInPath::Complete(DBObject::Root(root)) => DBDirObject::Root(root),
			UpdateItemsInPath::Complete(DBObject::File(_)) => {
				return Err(CacheError::remote(format!(
					"Path {parent_path} points to a file"
				)));
			}
			UpdateItemsInPath::Partial(remaining, _) => {
				return Err(CacheError::remote(format!(
					"Path {parent_path} does not point to a directory (remaining: {remaining})"
				)));
			}
		};

		let parent_dir_type = DirType::<'static, Normal>::from(parent);
		let dir = match created {
			Some(time) => {
				self.client
					.create_dir_with_created(
						&parent_dir_type,
						&name,
						DateTime::from_timestamp_millis(time).ok_or_else(|| {
							CacheError::conversion(format!(
								"Failed to convert timestamp {time} to DateTime"
							))
						})?,
					)
					.await?
			}
			None => self.client.create_dir(&parent_dir_type, &name).await?,
		};

		let mut conn = self.conn();
		let dir = DBDir::upsert_from_remote(&mut conn, dir)?;
		Ok(DirWithPathResponse {
			dir: dir.into(),
			id: dir_path,
		})
	}

	pub(crate) async fn trash_item(
		&self,
		path: FfiId,
	) -> Result<ObjectWithPathResponse, CacheError> {
		debug!("Trashing item at path: {}", path.0);
		// `stable/<id>` names ONE row: resolve it row-direct (see `resolve_stable_object`)
		// instead of walking a rebuilt display path that can land on a same-named sibling.
		let obj = if path.0.starts_with(STABLE_PREFIX) {
			self.resolve_stable_object(&path).await?
		} else {
			let path = self.canonicalize_id(&path)?;
			let path_values: PathFfiId<'_> = path.as_path()?;
			match self.update_items_in_path(&path_values).await? {
				UpdateItemsInPath::Complete(dbobject) => dbobject,
				// Server-confirmed gone (transport failures propagate above): trashing an item
				// that no longer exists must answer `.noSuchItem`, not a retried "unreachable".
				UpdateItemsInPath::Partial(_, _) => {
					return Err(CacheError::DoesNotExist(
						format!(
							"Path {} no longer resolves to an item",
							path_values.full_path
						)
						.into(),
					));
				}
			}
		};

		// Already in the trash: the replay of a trash another device (or a prior attempt)
		// applied — the stable branch above refreshes to the live head, so a trashed item
		// arrives here as one. Idempotent success, mirroring restore_item's guard in the
		// opposite direction; erroring instead read as a transient failure the system
		// retried without bound.
		if obj.parent().is_some_and(|parent| parent.is_trash()) {
			return Ok(ObjectWithPathResponse {
				id: FfiId(format!("trash/{}", obj.uuid())),
				object: obj.into(),
			});
		}
		let obj = match obj {
			DBObject::Root(root) => {
				return Err(CacheError::remote(format!(
					"Cannot remove root directory: {}",
					root.uuid
				)));
			}
			DBObject::Dir(dir) => {
				let mut remote_dir = dir.into();
				self.client.trash_dir(&mut remote_dir).await?;
				self.io_delete_local(remote_dir.uuid()).await?;
				let dir = DBDir::upsert_from_remote(&mut self.conn(), remote_dir)?;
				DBObject::Dir(dir)
			}
			DBObject::File(file) => {
				let mut remote_file = file.try_into()?;
				self.client.trash_file(&mut remote_file).await?;
				self.io_delete_local(remote_file.uuid()).await?;
				let file = DBFile::upsert_from_remote(&mut self.conn(), remote_file)?;
				// The local bytes are gone, so there is nothing left to upload — and the drain
				// skips trashed rows, so a marker left here would never be retried nor cleared.
				// Cleared on the row the upsert just wrote: the stable-scoped clear prefers a
				// live duplicate over this freshly-trashed row.
				sql::clear_pending_upload_by_uuid(&self.conn(), file.uuid)?;
				DBObject::File(file)
			}
		};
		Ok(ObjectWithPathResponse {
			id: FfiId(format!("trash/{}", obj.uuid())),
			object: obj.into(),
		})
	}

	pub(crate) async fn restore_item(
		&self,
		uuid: &str,
		to: Option<FfiId>,
	) -> Result<ObjectWithPathResponse, CacheError> {
		debug!("Untrashing item with UUID: {uuid} to parent: {to:?}");
		let uuid = self.resolve_uuid_or_stable(uuid)?;
		let object = {
			let conn = self.conn();
			// `.optional()`: a bare no-rows read used to surface as a raw SQL error, which iOS
			// maps to a transient retry — restoring an item the cache no longer knows then
			// retried forever instead of answering `.noSuchItem`.
			DBNonRootObject::select(&conn, uuid)
				.optional()?
				.ok_or_else(|| {
					CacheError::DoesNotExist(format!("No item to restore for uuid: {uuid}").into())
				})?
		};

		// we do this first to make sure we have a valid restore target
		let parent = match to {
			// An identity-form target resolves row-direct, like every other id-addressed
			// operation.
			Some(to_id) if to_id.0.starts_with(STABLE_PREFIX) => {
				let dir = DBDirObject::try_from(self.resolve_stable_object(&to_id).await?)
					.map_err(|e| {
						CacheError::remote(format!("Id {to_id} does not point to a directory: {e}"))
					})?;
				Some((dir, to_id))
			}
			Some(to_path) => {
				let to_path = self.canonicalize_id(&to_path)?.into_owned();
				let to_pvs: PathFfiId<'_> = to_path.as_path()?;
				match self.update_items_in_path(&to_pvs).await? {
					UpdateItemsInPath::Complete(DBObject::Dir(dir)) => {
						Some((DBDirObject::Dir(dir), to_path))
					}
					UpdateItemsInPath::Complete(DBObject::Root(root)) => {
						Some((DBDirObject::Root(root), to_path))
					}
					UpdateItemsInPath::Complete(DBObject::File(_)) => {
						return Err(CacheError::remote(format!(
							"Path {} points to a file",
							to_pvs.full_path
						)));
					}
					UpdateItemsInPath::Partial(_, _) => {
						return Err(CacheError::remote(format!(
							"Path {} does not point to a directory",
							to_pvs.full_path
						)));
					}
				}
			}
			None => None,
		};

		if !object.parent().is_some_and(|p| p.is_trash()) {
			return Err(CacheError::remote(format!(
				"Object with UUID {uuid} is not in the trash"
			)));
		}

		let object = match object {
			DBNonRootObject::File(file) => {
				let mut remote_file = file.try_into()?;
				self.client.restore_file(&mut remote_file).await?;
				let remote_file = self.client.get_file(remote_file.uuid()).await?;
				let mut conn = self.conn();
				let file = DBFile::upsert_from_remote(&mut conn, remote_file)?;
				DBNonRootObject::File(file)
			}
			DBNonRootObject::Dir(dir) => {
				let mut remote_dir: RemoteDirectory = dir.into();
				self.client.restore_dir(&mut remote_dir).await?;
				let remote_dir = self.client.get_dir(remote_dir.uuid()).await?;
				let mut conn = self.conn();
				let dir = DBDir::upsert_from_remote(&mut conn, remote_dir)?;
				DBNonRootObject::Dir(dir)
			}
		};

		if let Some((parent, _parent_path)) = parent
			&& object.certain_parent() != parent.uuid()
		{
			let item = self.inner_move_item(object, parent).await?;
			// A display path for the restored location when the cache can build one (the path
			// CTE already starts at the root). Joining the caller's target id with a uuid
			// produced a string valid in NO id namespace for identity-form targets
			// (`stable/<dir>/<uuid>`); the fallback is the item's own identity form instead.
			let id = sql::recursive_select_path_from_uuid(&self.conn(), item.uuid())?
				.map(FfiId)
				.unwrap_or_else(|| match &item {
					DBNonRootObject::File(file) => {
						FfiId(format!("{STABLE_PREFIX}{}", file.stable_uuid))
					}
					DBNonRootObject::Dir(dir) => FfiId(format!("{STABLE_PREFIX}{}", dir.uuid)),
				});
			return Ok(ObjectWithPathResponse {
				object: DBObject::from(item).into(),
				id,
			});
		}

		// The path CTE already starts at the root; prepending the root uuid again produced a
		// doubled first component.
		sql::recursive_select_path_from_uuid(&self.conn(), object.uuid())?
			.ok_or_else(|| {
				CacheError::remote(format!("Failed to get path for object with UUID {uuid}"))
			})
			.map(|s| ObjectWithPathResponse {
				id: FfiId(s),
				object: DBObject::from(object).into(),
			})
	}

	pub(crate) async fn move_item(
		&self,
		item: FfiId,
		new_parent: FfiId,
	) -> Result<ObjectWithPathResponse, CacheError> {
		debug!("Moving item {} to new parent {}", item.0, new_parent.0);
		// Identity-form (`stable/`) ids resolve row-direct on BOTH sides (see
		// `resolve_stable_object`); only the legacy path forms still walk a display path.
		let (obj, new_parent_dir) = futures::try_join!(
			async {
				if item.0.starts_with(STABLE_PREFIX) {
					return DBNonRootObject::try_from(self.resolve_stable_object(&item).await?)
						.map_err(|e| {
							CacheError::remote(format!(
								"Id {item} does not point to a non-root item: {e}"
							))
						});
				}
				let item = self.canonicalize_id(&item)?;
				let item_pvs: PathFfiId<'_> = item.as_path()?;
				let obj = match self.update_items_in_path(&item_pvs).await? {
					UpdateItemsInPath::Complete(obj) => {
						DBNonRootObject::try_from(obj).map_err(|e| {
							CacheError::remote(format!(
								"Path {} does not point to a non-root item: {}",
								item_pvs.full_path, e
							))
						})?
					}
					// Server-confirmed gone: moving an item that no longer exists answers
					// `.noSuchItem`, not a retried "unreachable".
					UpdateItemsInPath::Partial(remaining_path, _) => {
						return Err(CacheError::DoesNotExist(
							format!(
								"Path {} no longer resolves to an item, remaining: {}",
								item_pvs.full_path, remaining_path
							)
							.into(),
						));
					}
				};
				Ok(obj)
			},
			async {
				if new_parent.0.starts_with(STABLE_PREFIX) {
					return DBDirObject::try_from(self.resolve_stable_object(&new_parent).await?)
						.map_err(|e| {
							CacheError::remote(format!(
								"Id {new_parent} does not point to a directory: {e}"
							))
						});
				}
				let new_parent = self.canonicalize_id(&new_parent)?;
				let new_parent_pvs: PathFfiId<'_> = new_parent.as_path()?;
				match self.update_items_in_path(&new_parent_pvs).await? {
					UpdateItemsInPath::Complete(obj) => DBDirObject::try_from(obj).map_err(|e| {
						CacheError::remote(format!(
							"Path {} does not point to a directory: {}",
							new_parent_pvs.full_path, e
						))
					}),
					UpdateItemsInPath::Partial(remaining_path, _) => {
						Err(CacheError::remote(format!(
							"Path {} does not point to an item, remaining: {}",
							new_parent_pvs.full_path, remaining_path
						)))
					}
				}
			}
		)?;

		// A move of a TRASHED item is a restore: iOS decides .move vs .restore(to:) from an
		// unrefreshed local read, so a drag on a device that has not yet learned the item was
		// trashed elsewhere lands here. The plain move endpoint is not defined for trashed
		// items — route through the restore flow, which restores and then moves.
		if obj.parent().is_some_and(|parent| parent.is_trash()) {
			// Delegate with the RESOLVED row's uuid, not the caller's raw id: restore_item
			// parses a bare uuid (or stable/ form), and a legacy path-form id would die in the
			// parse after this branch already resolved it.
			return self
				.restore_item(&obj.uuid().to_string(), Some(new_parent))
				.await;
		}
		let obj = self.inner_move_item(obj, new_parent_dir).await?;
		// A display path for the new location when the cache can build one (the path CTE
		// already starts at the root); else the caller's own id, which stays valid — identity
		// survives a move.
		let id = sql::recursive_select_path_from_uuid(&self.conn(), obj.uuid())?
			.map(FfiId)
			.unwrap_or(item);
		Ok(ObjectWithPathResponse {
			object: DBObject::from(obj).into(),
			id,
		})
	}

	pub(crate) async fn rename_item(
		&self,
		item: FfiId,
		new_name: String,
	) -> Result<Option<ObjectWithPathResponse>, CacheError> {
		debug!("Renaming item {} to {}", item.0, new_name);
		// Identity-form (`stable/`) ids resolve row-direct (see `resolve_stable_object`): the
		// old walk relisted the parent and re-selected by display path, which lands on a
		// same-named sibling when names collide.
		let obj = if item.0.starts_with(STABLE_PREFIX) {
			let obj = DBNonRootObject::try_from(self.resolve_stable_object(&item).await?).map_err(
				|e| CacheError::remote(format!("Id {item} does not point to a non-root item: {e}")),
			)?;
			// The replay of an already-applied rename: nothing to do, and not an error.
			if obj.name() == Some(new_name.as_str()) {
				return Ok(None);
			}
			obj
		} else {
			let canonical = self.canonicalize_id(&item)?.into_owned();
			let item_pvs: PathFfiId<'_> = canonical.as_path()?;
			if item_pvs.name_or_uuid.is_empty() {
				return Err(CacheError::remote(format!(
					"Cannot rename item: {}",
					canonical.0
				)));
			} else if item_pvs.name_or_uuid == new_name {
				return Ok(None);
			}
			self.update_dir_children(&canonical.parent()).await?;
			match sql::select_object_at_path(&self.conn(), &item_pvs)? {
				Some(obj) => DBNonRootObject::try_from(obj).map_err(|e| {
					CacheError::remote(format!(
						"Path {} does not point to a non-root item: {}",
						item_pvs.full_path, e
					))
				})?,
				None => {
					// The parent was relisted just above, so a missing row is server-confirmed
					// gone from this path — `.noSuchItem`, not a retried "unreachable".
					return Err(CacheError::DoesNotExist(
						format!("Path {} no longer resolves to an item", item_pvs.full_path).into(),
					));
				}
			}
		};
		let obj = match obj {
			DBNonRootObject::Dir(dbdir) => {
				let mut remote_dir: RemoteDirectory = dbdir.into();
				let changes = DirectoryMetaChanges::default().name(&new_name)?;
				self.client
					.update_dir_metadata(&mut remote_dir, changes)
					.await?;
				let dir = DBDir::upsert_from_remote(&mut self.conn(), remote_dir)?;
				DBObject::Dir(dir)
			}
			DBNonRootObject::File(dbfile) => {
				let mut remote_file: RemoteFile = dbfile.try_into()?;
				let changes = FileMetaChanges::default().name(&new_name)?;
				self.client
					.update_file_metadata(&mut remote_file, changes)
					.await?;
				let file = DBFile::upsert_from_remote(&mut self.conn(), remote_file)?;
				DBObject::File(file)
			}
		};
		// A display path for the renamed item when the cache can build one (the path CTE
		// already starts at the root); else the caller's own id, which stays valid — identity
		// survives a rename.
		let id = sql::recursive_select_path_from_uuid(&self.conn(), obj.uuid())?
			.map(FfiId)
			.unwrap_or(item);
		Ok(Some(ObjectWithPathResponse {
			object: obj.into(),
			id,
		}))
	}

	pub(crate) async fn clear_local_cache(&self, item: FfiId) -> Result<(), CacheError> {
		debug!("Clearing local cache for item: {}", item.0);
		// A purely local operation: an identity-form id selects its row directly (no server
		// refresh needed and no display-path rebuild that could hit a same-named sibling).
		let obj = if item.0.starts_with(STABLE_PREFIX) {
			self.select_object_by_id(&item)?
		} else {
			let item = self.canonicalize_id(&item)?;
			let pvs = item.as_path()?;
			sql::select_object_at_path(&self.conn(), &pvs)?
		};
		let Some(obj) = obj else {
			return Ok(());
		};
		self.io_delete_local(obj.uuid()).await?;
		Ok(())
	}

	/// Retries every file still marked as having unuploaded local changes.
	///
	/// Best effort and independent per file: one that still fails keeps its marker for the next
	/// drain rather than aborting the rest. Returns how many reached the server.
	pub(crate) async fn retry_pending_uploads(&self) -> Result<u32, CacheError> {
		// A remote edit may have re-minted a marked row's uuid, leaving its bytes in a slot the
		// row no longer names. Reunite them first, or the "no local copy" check below reads a
		// recoverable edit as a resolved one.
		self.rescue_reminted_slots().await;
		let pending = sql::select_pending_uploads(&self.conn())?;
		if pending.is_empty() {
			return Ok(0);
		}
		debug!("Retrying {} pending upload(s)", pending.len());

		let mut uploaded = 0;
		for stable_uuid in pending {
			// A marked file whose local copy is gone has nothing left to upload — the cache was
			// cleared, or the item was evicted. Without this it would take the "content differs"
			// branch below and fail forever trying to read a file that is not there, keeping its
			// marker and its log noise for good.
			if !self.has_local_copy(stable_uuid).await? {
				// Unless the rescue above could not finish: an unrescued remint means the bytes
				// are still on disk under a retired uuid, and dropping the marker here is
				// exactly the silent loss the log exists to prevent. Keep it for the next drain.
				// Two SEPARATE statements: the connection guard is a temporary, and a second
				// `conn()` inside the same statement deadlocks on the non-reentrant mutex.
				let row = RawDBItem::select_by_stable(&self.conn(), stable_uuid.into())?;
				let unrescued = match row {
					Some(item) => sql::slot_remint_targets_uuid(&self.conn(), item.uuid)?,
					None => false,
				};
				if unrescued {
					tracing::warn!(
						"Pending upload for {stable_uuid} still has an unrescued reminted slot; \
						 keeping the marker"
					);
					continue;
				}
				debug!(
					"Pending upload for {stable_uuid} has no local file left, dropping the marker"
				);
				sql::clear_pending_upload(&self.conn(), stable_uuid)?;
				continue;
			}

			// Addressed through the stable namespace: the file may have been renamed or moved
			// since the edit, and a name path would no longer find it.
			let id = FfiId(format!("stable/{stable_uuid}"));
			match self.upload_file_if_changed(id, None).await {
				Ok(_) => uploaded += 1,
				Err(e) => {
					// Trashing clears the marker and deletes the local bytes, so an item trashed
					// between the check above and here fails the upload for a reason that is the
					// system working. Warning about it would report an edit at risk that is not.
					if self.was_trashed(stable_uuid) {
						debug!(
							"Pending upload for {stable_uuid} was trashed mid-drain, not retrying"
						);
					} else {
						tracing::warn!(
							"Pending upload for {stable_uuid} failed again, still marked: {e}"
						);
					}
				}
			}
		}
		Ok(uploaded)
	}

	/// Drops the pending-upload marker of the file `id` names (see
	/// [`FilenMobileCacheState::drop_pending_upload`]), under the item's lock so an edit being
	/// marked or uploaded meanwhile finishes first.
	pub(crate) async fn drop_pending_upload(&self, id: &FfiId) -> Result<(), CacheError> {
		let file = match self.select_file_by_id(id) {
			Ok(file) => file,
			Err(CacheError::DoesNotExist(_)) => return Ok(()),
			Err(error) => return Err(error),
		};
		let _local_file_guard = self.lock_local_file(file.uuid).await;
		sql::clear_pending_upload(&self.conn(), file.stable_uuid)?;
		Ok(())
	}

	/// Uploads the bytes at `os_path` as the file `id`'s new version unless the copy taken of them
	/// does not hash to `expect` (see [`FilenMobileCacheState::upload_checked_version`]).
	///
	/// The marker goes on before the bytes land and comes off before this returns, whatever the
	/// outcome: while the upload runs it keeps the cache's size sweep off the slot, and after it,
	/// the caller's own file is the edit.
	pub(crate) async fn upload_checked_version(
		&self,
		id: &FfiId,
		os_path: &str,
		expect: [u8; 32],
	) -> Result<CheckedUpload, CacheError> {
		debug!("Uploading a checked version of {} from {os_path}", id.0);
		let file = self.select_file_by_id(id)?;
		let DBFileMeta::Decoded(meta) = &file.meta else {
			return Err(CacheError::remote(format!(
				"File {} does not have decoded metadata",
				file.uuid
			)));
		};
		// One guard for the whole edit, as in `modify_file_content`: the upload is handed it.
		let local_file_guard = self.lock_local_file(file.uuid).await;
		sql::mark_pending_upload(
			&self.conn(),
			file.stable_uuid,
			chrono::Utc::now().timestamp_millis(),
		)?;
		let outcome = self
			.upload_checked_marked(&file, meta, os_path, expect, &local_file_guard)
			.await;
		// Under the guard still, so no edit of this file starts between the outcome and this.
		let cleared = sql::clear_pending_upload(&self.conn(), file.stable_uuid);
		drop(local_file_guard);
		let outcome = outcome?;
		cleared?;
		Ok(outcome)
	}

	/// Copies the edit the slot of the file `id` holds to the new file `dest` (see
	/// [`FilenMobileCacheState::copy_pending_upload`]), under the item's lock so an edit being
	/// marked or uploaded meanwhile finishes first.
	pub(crate) async fn copy_pending_upload(
		&self,
		id: &FfiId,
		dest: &Path,
	) -> Result<PendingCopy, CacheError> {
		// A remote edit may have re-minted the row's uuid with the edit in the old slot: reunited
		// first, as the drain does, or the edit reads as gone.
		self.rescue_reminted_slots().await;
		let file = match self.select_file_by_id(id) {
			Ok(file) => file,
			Err(CacheError::DoesNotExist(_)) => return Ok(PendingCopy::Nothing),
			Err(error) => return Err(error),
		};
		let _local_file_guard = self.lock_local_file(file.uuid).await;
		if !self.has_pending_upload(file.stable_uuid)? {
			return Ok(PendingCopy::Nothing);
		}
		let (name, declared) = match &file.meta {
			DBFileMeta::Decoded(meta) => (Some(meta.name.as_str()), meta.hash),
			_ => (None, None),
		};
		match self.hash_local_file(file.uuid, name).await? {
			None => {
				// The same rule as the drain's: bytes still on disk under a retired uuid keep the
				// marker; bytes that are gone leave nothing to copy.
				if sql::slot_remint_targets_uuid(&self.conn(), file.uuid)? {
					return Err(CacheError::io(format!(
						"the edit of {} is in a re-minted slot not reunited yet",
						file.stable_uuid
					)));
				}
				sql::clear_pending_upload(&self.conn(), file.stable_uuid)?;
				return Ok(PendingCopy::Nothing);
			}
			Some(held) if Some(<[u8; 32]>::from(held)) == declared => {
				sql::clear_pending_upload(&self.conn(), file.stable_uuid)?;
				return Ok(PendingCopy::Nothing);
			}
			Some(_) => {}
		}
		let slot = self.get_cached_file_path_from_name(&file.uuid.to_string(), name);
		let dest = dest.to_owned();
		tokio::task::spawn_blocking(move || copy_to_new_file(&slot, &dest))
			.await
			.map_err(|error| CacheError::io(format!("the copy task failed: {error}")))??;
		Ok(PendingCopy::Copied)
	}

	/// The body of [`Self::upload_checked_version`], the file marked and its guard held.
	async fn upload_checked_marked(
		&self,
		file: &DBFile,
		meta: &DBDecryptedFileMeta,
		os_path: &str,
		expect: [u8; 32],
		local_file_guard: &tokio::sync::OwnedMutexGuard<()>,
	) -> Result<CheckedUpload, CacheError> {
		self.io_import_cached_file(file.uuid, Some(&meta.name), Path::new(os_path))
			.await?;
		let copied = self.hash_local_file(file.uuid, Some(&meta.name)).await?;
		if copied.map(<[u8; 32]>::from) != Some(expect) {
			// Written while it was copied: the slot holds bytes the caller never hashed, which may
			// be torn, under the row's uuid, where a read offline would serve them as the version.
			// Removed, so the next read downloads the version instead.
			let slot =
				self.get_cached_file_path_from_name(&file.uuid.to_string(), Some(&meta.name));
			match tokio::fs::remove_file(&slot).await {
				Ok(()) => {}
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
				Err(e) => return Err(e.into()),
			}
			self.drop_materialised(file.uuid);
			return Ok(CheckedUpload::Changed);
		}
		if meta.hash == Some(expect) {
			// The server's content already: the file as it is.
			let mut unchanged = file.clone();
			unchanged.pending_upload_at = None;
			return Ok(CheckedUpload::Uploaded(Box::new(unchanged.into())));
		}
		let (remote_file, _new_uuid_guard) = self
			.upload_marked_edit(file, meta, local_file_guard, None)
			.await?;
		let mut uploaded = DBFile::upsert_from_remote(&mut self.conn(), remote_file)?;
		// The upload renamed the slot under the uuid the server minted for this version.
		self.record_materialised(uploaded.uuid);
		// Cleared by the caller, before it returns.
		uploaded.pending_upload_at = None;
		Ok(CheckedUpload::Uploaded(Box::new(uploaded.into())))
	}

	/// Whether the file behind a stable id still has an edit that has not reached the server.
	///
	/// Queried rather than read off a cached row: callers act on this under the per-item lock, and
	/// a row read before that lock was taken cannot see a marker written while it was held.
	fn has_pending_upload(&self, stable_uuid: StableUuid) -> Result<bool, CacheError> {
		Ok(sql::select_pending_upload_at(&self.conn(), stable_uuid)?.is_some())
	}

	/// Whether the item behind a stable id has since been trashed. Best effort: a lookup failure
	/// reports `false`, which only means the caller keeps its louder message.
	fn was_trashed(&self, stable_uuid: StableUuid) -> bool {
		RawDBItem::select_by_stable(&self.conn(), stable_uuid.into())
			.ok()
			.flatten()
			.is_some_and(|item| matches!(item.parent, Some(ParentUuid::Trash(_))))
	}

	/// Whether a cached copy of the file is still on disk.
	///
	/// Keyed on the stable id, because that is what the pending markers are keyed on — while the
	/// cached copy lives under the file's CURRENT uuid, which an edit re-mints. Looking the row up
	/// by the stable id first is what keeps the two in step.
	async fn has_local_copy(&self, stable_uuid: StableUuid) -> Result<bool, CacheError> {
		let Some(item) = RawDBItem::select_by_stable(&self.conn(), stable_uuid.into())? else {
			return Ok(false);
		};
		let Some(file) = DBFile::select(&self.conn(), item.uuid).optional()? else {
			return Ok(false);
		};
		let name = match &file.meta {
			DBFileMeta::Decoded(meta) => Some(meta.name.clone()),
			_ => None,
		};
		Ok(self
			.hash_local_file(file.uuid, name.as_deref())
			.await?
			.is_some())
	}

	/// How many files have local changes that have not reached the server.
	pub(crate) fn pending_upload_count(&self) -> Result<u32, CacheError> {
		Ok(u32::try_from(sql::select_pending_uploads(&self.conn())?.len()).unwrap_or(u32::MAX))
	}

	pub(crate) async fn clear_local_cache_by_uuid(&self, uuid: &str) -> Result<(), CacheError> {
		debug!("Clearing local cache for item with uuid: {uuid}");
		let obj =
			match DBObject::select(&self.conn(), self.resolve_uuid_or_stable(uuid)?).optional()? {
				Some(obj) => obj,
				None => return Ok(()),
			};
		self.io_delete_local(obj.uuid()).await?;
		Ok(())
	}

	pub(crate) async fn delete_item(&self, item: FfiId) -> Result<(), CacheError> {
		debug!("Deleting object at path: {}", item.0);
		// Identity-form (`stable/`) ids resolve row-direct (see `resolve_stable_object`) — a
		// PERMANENT delete through a rebuilt display path landing on a same-named sibling is the
		// worst possible wrong-row outcome. An id the server no longer knows deletes nothing and
		// succeeds, matching the Trash/Recents arm's tolerance below.
		if item.0.starts_with(STABLE_PREFIX) {
			let obj = match self.resolve_stable_object(&item).await {
				Ok(obj) => Some(obj),
				Err(CacheError::DoesNotExist(_)) => None,
				Err(e) => return Err(e),
			};
			return self.inner_delete_item(obj).await;
		}
		let item = self.canonicalize_id(&item)?;
		let pvs = item.as_parsed()?;
		let obj = match pvs {
			ParsedFfiId::Trash(uuid_id) | ParsedFfiId::Recents(uuid_id) => DBObject::select(
				&self.conn(),
				uuid_id.uuid.ok_or_else(|| {
					CacheError::Unsupported(
						format!("Cannot delete item at path: {}", item.0).into(),
					)
				})?,
			)
			.optional()?,
			ParsedFfiId::Path(path_values) => {
				Some(match self.update_items_in_path(&path_values).await? {
					UpdateItemsInPath::Complete(obj) => obj,
					// Server-confirmed gone: a delete of an already-gone item answers
					// `.noSuchItem` (which the system treats as "already deleted"), matching
					// the Trash/Recents arm's tolerance above instead of retrying forever.
					UpdateItemsInPath::Partial(_, _) => {
						return Err(CacheError::DoesNotExist(
							format!("Path {} no longer resolves to an item", item.0).into(),
						));
					}
				})
			}
		};
		self.inner_delete_item(obj).await
	}

	/// The delete every resolution branch funnels into; `None` (nothing to delete) succeeds.
	async fn inner_delete_item(&self, obj: Option<DBObject>) -> Result<(), CacheError> {
		let Some(obj) = obj else {
			return Ok(());
		};

		match obj {
			DBObject::Root(_) => {
				return Err(CacheError::remote("Cannot delete root directory"));
			}
			DBObject::Dir(dir) => {
				self.io_delete_local(dir.uuid).await?;
				let remote_dir: RemoteDirectory = dir.into();
				let uuid = remote_dir.uuid();
				self.client.delete_dir_permanently(remote_dir).await?;
				sql::delete_item(&mut self.conn(), uuid)?;
				debug!("Successfully deleted dir {uuid}");
			}
			DBObject::File(file) => {
				self.io_delete_local(file.uuid).await?;
				let remote_file: RemoteFile = file.try_into()?;
				let uuid = remote_file.uuid();
				self.client.delete_file_permanently(remote_file).await?;
				sql::delete_item(&mut self.conn(), uuid)?;
				debug!("Successfully deleted file {uuid}");
			}
		}
		Ok(())
	}

	pub(crate) async fn set_favorite_rank(
		&self,
		item: FfiId,
		favorite_rank: i64,
	) -> Result<ObjectWithPathResponse, CacheError> {
		debug!(
			"Setting favorite rank for item: {}, rank: {}",
			item.0, favorite_rank
		);
		// Identity-form (`stable/`) ids select their row directly — a display-path rebuild can
		// hit a same-named sibling. No server refresh: the favorite call itself is the
		// authoritative operation, keyed on the row's uuid.
		if item.0.starts_with(STABLE_PREFIX) {
			let obj = self.select_object_by_id(&item)?.ok_or_else(|| {
				CacheError::DoesNotExist(format!("No item found for id: {item}").into())
			})?;
			let obj = self.inner_set_favorite_rank(obj, favorite_rank).await?;
			// Echo the same id family the display-path resolution produced: the trash form for
			// a trashed item (further operations address it there), the bare uuid for a root,
			// the caller's own identity form otherwise.
			let id = match &obj {
				DBObject::File(file) if file.parent.is_trash() => {
					FfiId(format!("trash/{}", file.uuid))
				}
				DBObject::Dir(dir) if dir.parent.is_trash() => FfiId(format!("trash/{}", dir.uuid)),
				DBObject::Root(root) => FfiId(root.uuid.to_string()),
				_ => item,
			};
			return Ok(ObjectWithPathResponse {
				object: obj.into(),
				id,
			});
		}
		let item = self.canonicalize_id(&item)?;
		let pvs = item.as_parsed()?;
		let obj = match pvs {
			ParsedFfiId::Trash(uuid_id) | ParsedFfiId::Recents(uuid_id) => DBObject::select(
				&self.conn(),
				uuid_id.uuid.ok_or_else(|| {
					CacheError::Unsupported(
						format!("Cannot set favorite rank for item at path: {}", item.0).into(),
					)
				})?,
			)
			.optional()?,
			ParsedFfiId::Path(path_values) => {
				Some(match self.update_items_in_path(&path_values).await? {
					UpdateItemsInPath::Complete(obj) => obj,
					// Server-confirmed gone — `.noSuchItem`, not a retried "unreachable".
					UpdateItemsInPath::Partial(_, _) => {
						return Err(CacheError::DoesNotExist(
							format!("Path {} no longer resolves to an item", item.0).into(),
						));
					}
				})
			}
		}
		.ok_or_else(|| CacheError::remote(format!("No item found at path: {}", item.0)))?;
		let obj = self.inner_set_favorite_rank(obj, favorite_rank).await?;
		Ok(ObjectWithPathResponse {
			object: obj.into(),
			id: item.into_owned(),
		})
	}

	/// The favorite update every resolution branch funnels into.
	async fn inner_set_favorite_rank(
		&self,
		obj: DBObject,
		favorite_rank: i64,
	) -> Result<DBObject, CacheError> {
		let obj = match obj {
			DBObject::File(mut dbfile) if favorite_rank != dbfile.favorite_rank => {
				if (favorite_rank > 0) != (dbfile.favorite_rank > 0) {
					// update server-side favorite status
					let mut remote_file: RemoteFile = dbfile.try_into()?;
					self.client
						.set_file_favorite(&mut remote_file, favorite_rank > 0)
						.await?;
					dbfile = DBFile::upsert_from_remote(&mut self.conn(), remote_file)?;
				}
				// update local favorite rank
				dbfile.update_favorite_rank(&self.conn(), favorite_rank)?;
				DBObject::File(dbfile)
			}
			DBObject::Dir(mut dbdir) if favorite_rank != dbdir.favorite_rank => {
				if (favorite_rank > 0) != (dbdir.favorite_rank > 0) {
					// update server-side favorite status
					let mut remote_dir: RemoteDirectory = dbdir.into();
					self.client
						.set_dir_favorite(&mut remote_dir, favorite_rank > 0)
						.await?;
					dbdir = DBDir::upsert_from_remote(&mut self.conn(), remote_dir)?;
				}
				// update local favorite rank
				dbdir.update_favorite_rank(&self.conn(), favorite_rank)?;
				DBObject::Dir(dbdir)
			}
			DBObject::Root(_) => {
				return Err(CacheError::remote(
					"Cannot set favorite rank for root directory",
				));
			}
			obj => obj,
		};
		Ok(obj)
	}

	async fn inner_download_file_if_changed(
		&self,
		old_file: Option<DBFile>,
		file: DBFile,
		progress_callback: Option<Arc<dyn ProgressCallback>>,
		abort: Option<Arc<FfiAbortSignal>>,
	) -> Result<String, CacheError> {
		let file: RemoteFile = file.try_into()?;
		// Before the lock (the rescue takes per-item locks of its own): a remote edit may have
		// re-minted this row's uuid with an unsent local edit in the old slot, and the freshness
		// check below must see those bytes under the CURRENT uuid — or it reads "no local copy",
		// drops the marker, and downloads the server head over the only record of the edit.
		self.rescue_reminted_slots().await;
		// Held for the whole check-then-download: without it a concurrent clear can delete the
		// file between the freshness check and the write, or evict what we just downloaded.
		let _local_file_guard = self.lock_local_file(file.uuid()).await;
		// An edit that has not reached the server yet is indistinguishable, to the freshness
		// check below, from a stale cache entry: the bytes simply differ. Overwriting it would
		// destroy the edit, and the drain would then find local and server agreeing and clear the
		// marker as though it had uploaded. Serve what is on disk instead and leave the
		// divergence to retry_pending_uploads, which is what exists to resolve it.
		//
		// Read under the lock rather than from the row we were handed: an upload marks the file
		// while holding this same lock, so a snapshot taken before it says "no marker" for
		// precisely the edit worth protecting — the one whose upload just failed.
		let has_pending_upload = self.has_pending_upload(file.stable_uuid())?;
		let local_hash = self.hash_local_file(file.uuid(), file.name()).await;
		// This probe is the authoritative answer to whether the file's bytes are in the cache
		// directory, which is exactly what the materialisation marker records — so record it here,
		// where it is known, rather than in each of the branches below. It is also the one place
		// that notices bytes disappearing without any of our own deletion paths having run.
		match &local_hash {
			Ok(Some(_)) => self.record_materialised(file.uuid()),
			Ok(None) => self.drop_materialised(file.uuid()),
			Err(_) => {}
		}
		match (file.hash(), local_hash) {
			(Some(remote_hash), Ok(Some(local_hash))) => {
				// Remote file has a hash and local file exists
				if remote_hash == local_hash || has_pending_upload {
					return self
						.get_cached_file_path(&file)
						.into_os_string()
						.into_string()
						.map_err(|e| {
							CacheError::conversion(format!(
								"Failed to convert path to string: {e:?}"
							))
						});
				}
			}
			(None, Ok(Some(_))) => {
				// Remote file does not have a hash but local file exists
				if has_pending_upload || old_file.is_some_and(|old_file| old_file == file) {
					return self
						.get_cached_file_path(&file)
						.into_os_string()
						.into_string()
						.map_err(|e| {
							CacheError::conversion(format!(
								"Failed to convert path to string: {e:?}"
							))
						});
				}
			}
			(_, Ok(None)) => {
				// Local file does not exist. Anything the marker described went with it — a cache
				// clear, or the size-budget sweep — so drop it rather than leave the freshness
				// bypass above armed over bytes that are gone. Same rule the drain applies.
				if has_pending_upload {
					sql::clear_pending_upload(&self.conn(), file.stable_uuid())?;
				}
			}
			(_, Err(e)) => {
				return Err(e.into());
			}
		}

		// Only the fetch is abortable, and it is drop-safe: the bytes land in the tmp directory and
		// are renamed into the cache slot as the last thing a download does, so giving up leaves
		// the slot exactly as it was — and the materialisation marker, written after that rename,
		// unwritten.
		with_abort(
			abort.as_ref(),
			self.download_file_io(&file, progress_callback),
		)
		.await?
		.into_os_string()
		.into_string()
		.map_err(|e| CacheError::conversion(format!("Failed to convert path to string: {e:?}")))
	}

	async fn inner_move_item(
		&self,
		item: DBNonRootObject,
		new_parent: DBDirObject,
	) -> Result<DBNonRootObject, CacheError> {
		match item {
			DBNonRootObject::Dir(dir) => {
				let mut remote_dir: RemoteDirectory = dir.into();
				self.client
					.move_dir(&mut remote_dir, &new_parent.into())
					.await?;
				let mut conn = self.conn();

				Ok(DBNonRootObject::Dir(DBDir::upsert_from_remote(
					&mut conn, remote_dir,
				)?))
			}
			DBNonRootObject::File(file) => {
				let mut remote_file: RemoteFile = file.try_into()?;
				self.client
					.move_file(&mut remote_file, &new_parent.into())
					.await?;
				let mut conn = self.conn();
				Ok(DBNonRootObject::File(DBFile::upsert_from_remote(
					&mut conn,
					remote_file,
				)?))
			}
		}
	}

	pub(crate) async fn inner_update_dir(&self, dir: &mut DBDirObject) -> Result<(), CacheError> {
		// Held across fetch AND apply — see `AuthCacheState::listing_barrier`.
		let _listing = self.listing_barrier.read().await;
		let (dirs, files) = self
			.client
			.list_dir(&DirType::from(&*dir), None::<&fn(u64, Option<u64>)>)
			.await?;
		// A child absent from this listing is not necessarily deleted: another device may have
		// MOVED it. The sweep treats absence as deletion — for a dir that cascades an
		// authoritative tombstone through the entire subtree, and for a file it retires a row
		// whose `local_data` (Finder/Files tags) nothing can rebuild. Ask the server which it
		// was before the sweep runs.
		let spare = self
			.reconcile_missing_children(dir.uuid(), &dirs, &files)
			.await?;
		let mut conn = self.conn();
		dir.update_dir_last_listed_now(&conn)?;
		dir.update_children(&mut conn, dirs, files, &spare)?;
		Ok(())
	}

	/// Reconciles the cached children of `parent` that a fresh listing no longer contains,
	/// before the listing's sweep runs: a child the server still knows is re-parented in place
	/// (it was moved — a dir's subtree keeps hanging off it, a file keeps its `local_data`, no
	/// tombstones), a child the server definitively does not know is left for the sweep to
	/// delete, and a child that cannot be verified (network/server failure) is returned for the
	/// sweep to SPARE this round — the destructive guess is the one this exists to avoid.
	///
	/// Dirs are asked about by uuid (never re-minted), files by their whole-life id — an edit
	/// re-mints a file's uuid, so a head that is merely newer than our row is still IN the
	/// listing under its stable id and is never probed. Missing files, then, are exactly the
	/// moved/trashed/deleted ones, which is what keeps the common case at zero probes.
	///
	/// A re-parented child whose new parent the cache does not know yet resolves like any
	/// unknown id, one level per ask.
	async fn reconcile_missing_children(
		&self,
		parent: Uuid,
		listed_dirs: &[RemoteDirectory],
		listed_files: &[RemoteFile],
	) -> Result<Vec<Uuid>, CacheError> {
		let mut spare = self.reconcile_missing_subdirs(parent, listed_dirs).await?;
		spare.extend(self.reconcile_missing_files(parent, listed_files).await?);
		Ok(spare)
	}

	async fn reconcile_missing_subdirs(
		&self,
		parent: Uuid,
		listed: &[RemoteDirectory],
	) -> Result<Vec<Uuid>, CacheError> {
		let cached = sql::select_child_dir_uuids(&self.conn(), parent)?;
		if cached.is_empty() {
			return Ok(Vec::new());
		}
		let listed_uuids: HashSet<Uuid> = listed.iter().map(|dir| dir.uuid()).collect();
		let missing: Vec<Uuid> = cached
			.into_iter()
			.filter(|uuid| !listed_uuids.contains(uuid))
			.collect();
		if missing.is_empty() {
			return Ok(Vec::new());
		}
		if missing.len() > RECONCILE_PROBE_CAP {
			tracing::warn!(
				"{} subdirectories vanished from one listing of {parent}; trusting the listing \
				 (bulk delete) instead of probing each",
				missing.len()
			);
			return Ok(Vec::new());
		}
		let probed: Vec<(Uuid, Result<RemoteDirectory, filen_sdk_rs::error::Error>)> =
			futures::stream::iter(
				missing
					.into_iter()
					.map(|uuid| async move { (uuid, self.client.get_dir(uuid).await) }),
			)
			.buffer_unordered(RECONCILE_PROBE_CONCURRENCY)
			.collect()
			.await;
		let mut spare = Vec::new();
		for (uuid, result) in probed {
			match result {
				// Spared as well as applied: the sweep that follows re-marks everything under
				// `parent` and deletes what the fresh listing lacks. A dir the probe just proved
				// alive UNDER THIS SAME PARENT (created or moved in after the listing snapshot)
				// would otherwise be upserted and then swept — an authoritative tombstone for a
				// live subtree. A dir the upsert re-parented elsewhere ignores the unmark.
				Ok(remote_dir) => {
					debug!("dir {uuid} is alive on the server; keeping it");
					DBDir::upsert_from_remote(&mut self.conn(), remote_dir)?;
					spare.push(uuid);
				}
				// The one answer that means gone — the sweep deletes and tombstones it.
				// Release any pending markers below it first, exactly as the trashed
				// counterpart does: those markers are what spare this dir from the
				// sweep every round, so leaving them makes the phantom permanent —
				// re-probed and re-failed on every refresh, and re-minted onto a new
				// directory if the name is ever reused. The edits they stood for lost
				// their upload target when the server dropped the lineage.
				Err(e) if e.kind() == ErrorKind::FolderNotFound => {
					let released = sql::clear_pending_upload_subtree(&self.conn(), uuid)?;
					debug!(
						"dir {uuid} is permanently gone; released {released} pending marker(s) \
						 below it for the sweep"
					);
				}
				Err(e) => {
					debug!("could not verify missing dir {uuid} ({e}); sparing it this round");
					spare.push(uuid);
				}
			}
		}
		Ok(spare)
	}

	/// The file half of [`Self::reconcile_missing_children`]. Matched and probed by the
	/// whole-life id (see there), so a moved file is re-parented in place — row, materialised
	/// bytes and `local_data` intact — instead of being retired with a tombstone the system
	/// obeys by deleting a live file from disk.
	async fn reconcile_missing_files(
		&self,
		parent: Uuid,
		listed: &[RemoteFile],
	) -> Result<Vec<Uuid>, CacheError> {
		let cached = sql::select_child_file_stables(&self.conn(), parent)?;
		if cached.is_empty() {
			return Ok(Vec::new());
		}
		let listed_stables: HashSet<StableUuid> =
			listed.iter().map(|file| file.stable_uuid()).collect();
		let missing: Vec<StableUuid> = cached
			.into_iter()
			.filter(|stable| !listed_stables.contains(stable))
			.collect();
		if missing.is_empty() {
			return Ok(Vec::new());
		}
		if missing.len() > RECONCILE_PROBE_CAP {
			// A bulk delete or emptied folder: trust the listing rather than gate its
			// presentation on a probe storm. Rows holding an unsent edit are spared by the
			// sweep's own pending guard, so there is no data loss down this branch.
			tracing::warn!(
				"{} files vanished from one listing of {parent}; trusting the listing (bulk \
				 delete) instead of probing each",
				missing.len()
			);
			return Ok(Vec::new());
		}
		let probed: Vec<(StableUuid, Result<RemoteFile, filen_sdk_rs::error::Error>)> =
			futures::stream::iter(missing.into_iter().map(|stable| async move {
				(stable, self.client.get_file_by_stable_uuid(stable).await)
			}))
			.buffer_unordered(RECONCILE_PROBE_CONCURRENCY)
			.collect()
			.await;
		let mut spare = Vec::new();
		for (stable, result) in probed {
			match result {
				// Alive: moved, trashed, or edited-and-listed-late. The upsert lands the head on
				// this very row (stable tier), re-parenting or trashing it in place. Spare the
				// row the upsert just wrote — the sweep re-marks everything under `parent`, and
				// a head still under this parent would otherwise be upserted and then swept.
				Ok(head) => {
					debug!("file lineage {stable} is alive on the server; keeping it");
					let file = DBFile::upsert_from_remote(&mut self.conn(), head)?;
					spare.push(file.uuid);
				}
				// Definitively gone — whole lineage, not just a version (`v3/file/stable`
				// answers for the lineage). Release any pending marker so the phantom converges
				// instead of being re-spared and re-probed forever; the edit it stood for lost
				// its upload target with the lineage.
				Err(e) if e.kind() == ErrorKind::FileNotFound => {
					let row = RawDBItem::select_by_stable(&self.conn(), stable.into())?;
					if let Some(row) = row {
						let released = sql::clear_pending_upload_by_uuid(&self.conn(), row.uuid)?;
						if released > 0 {
							debug!(
								"file lineage {stable} is permanently gone; released its pending \
								 marker for the sweep"
							);
						}
					}
				}
				Err(e) => {
					debug!("could not verify missing file {stable} ({e}); sparing it this round");
					if let Some(row) = RawDBItem::select_by_stable(&self.conn(), stable.into())? {
						spare.push(row.uuid);
					}
				}
			}
		}
		Ok(spare)
	}
}

/// The server lookups a trash relist makes about the cached trashed rows its listing no longer
/// contains. [`Client`] answers them in production; the tests answer them without a server.
trait TrashLookup {
	/// See [`Client::get_dir`].
	async fn dir(&self, uuid: Uuid) -> Result<RemoteDirectory, SdkError>;
	/// See [`Client::get_file_by_stable_uuid`]; batched by the request batcher.
	async fn file_by_stable_uuid(&self, stable_uuid: StableUuid) -> Result<RemoteFile, SdkError>;
}

impl TrashLookup for Client {
	async fn dir(&self, uuid: Uuid) -> Result<RemoteDirectory, SdkError> {
		self.get_dir(uuid).await
	}

	async fn file_by_stable_uuid(&self, stable_uuid: StableUuid) -> Result<RemoteFile, SdkError> {
		self.get_file_by_stable_uuid(stable_uuid).await
	}
}

/// The trash-listing counterpart of [`AuthCacheState::reconcile_missing_subdirs`]: cached
/// trashed rows missing from the fresh trash listing are asked about by identity — a dir by its
/// uuid, a file by its whole-life id (a restore does not re-mint either). Which of them are
/// asked about is [`plan_trash_probes`]'s choice: every file, and the newest-trashed dirs up to
/// [`RECONCILE_PROBE_CAP`]. Returns the uuids the sweep must spare.
async fn reconcile_missing_trashed(
	conn: &Mutex<Connection>,
	lookup: &impl TrashLookup,
	listed_dirs: &[RemoteDirectory],
	listed_files: &[RemoteFile],
) -> Result<Vec<Uuid>, CacheError> {
	let cached = sql::select_trash(&lock_conn(conn), None)?;
	if cached.is_empty() {
		return Ok(Vec::new());
	}
	let listed: HashSet<Uuid> = listed_dirs
		.iter()
		.map(|dir| dir.uuid())
		.chain(listed_files.iter().map(|file| file.uuid()))
		.collect();
	let TrashProbes {
		files,
		dirs,
		spared_dirs: mut spare,
	} = plan_trash_probes(
		cached
			.into_iter()
			.filter(|item| !listed.contains(&item.uuid()))
			.map(MissingTrashed::from),
	);
	if files.is_empty() && dirs.is_empty() {
		return Ok(spare);
	}
	if spare.is_empty() {
		tracing::info!(
			"{} cached trashed files and {} dirs vanished from one trash listing; probing every \
			 one",
			files.len(),
			dirs.len()
		);
	} else {
		tracing::warn!(
			"{} cached trashed files and {} dirs vanished from one trash listing; probing every \
			 file and the {} newest dirs, sparing the other dirs this round",
			files.len(),
			dirs.len() + spare.len(),
			dirs.len()
		);
	}
	// The dir and file probes run side by side, each into its own spare list: the relist holds
	// the listing barrier throughout, so the dirs' round trips must not delay the first file
	// chunk.
	let mut spared_files = Vec::new();
	futures::try_join!(
		probe_missing_trashed_dirs(conn, lookup, dirs, &mut spare),
		probe_missing_trashed_files(conn, lookup, &files, &mut spared_files),
	)?;
	spare.append(&mut spared_files);
	Ok(spare)
}

/// Asks the server about each of `dirs`, cached trashed dirs the trash listing no longer
/// contains, and applies the answers; the uuids the sweep must spare go to `spare`.
async fn probe_missing_trashed_dirs(
	conn: &Mutex<Connection>,
	lookup: &impl TrashLookup,
	dirs: Vec<Uuid>,
	spare: &mut Vec<Uuid>,
) -> Result<(), CacheError> {
	let probed: Vec<(Uuid, Result<RemoteDirectory, SdkError>)> = futures::stream::iter(
		dirs.into_iter()
			.map(|uuid| async move { (uuid, lookup.dir(uuid).await) }),
	)
	.buffer_unordered(RECONCILE_PROBE_CONCURRENCY)
	.collect()
	.await;
	for (uuid, probe) in probed {
		match probe {
			// Every Ok answer is SPARED as well as applied: the sweep that follows re-marks
			// everything in its scope and deletes what the fresh listing does not contain —
			// which is exactly these rows. Without the spare, the probe's own proof of life was
			// upserted and then swept, tombstoning an item the server just confirmed exists. A
			// row the upsert moved out of the sweep's scope ignores the unmark.
			Ok(remote_dir) => {
				debug!("trashed dir {uuid} is alive on the server; keeping it");
				DBDir::upsert_from_remote(&mut lock_conn(conn), remote_dir)?;
				spare.push(uuid);
			}
			Err(e) if e.kind() == ErrorKind::FolderNotFound => {
				// The lineage is permanently gone, and any unsent edit below it has lost its
				// upload target. The descendant markers are also what spare this dir from the
				// sweep every round — left in place, the phantom never converges: re-spared,
				// re-probed, and re-failed on every refresh forever.
				let released = sql::clear_pending_upload_subtree(&lock_conn(conn), uuid)?;
				debug!(
					"trashed dir {uuid} is permanently gone; released {released} pending \
					 marker(s) below it for the sweep"
				);
			}
			Err(e) => {
				debug!("could not verify missing trashed dir {uuid} ({e}); sparing it");
				spare.push(uuid);
			}
		}
	}
	Ok(())
}

/// Asks the server about each of `files`, cached trashed files the trash listing no longer
/// contains (their uuid and whole-life id), and applies the answers; the uuids the sweep must
/// spare go to `spare`.
///
/// The files are looked up in chunks of [`TRASH_FILE_PROBE_WIDTH`], one chunk at a time: all of
/// a chunk's lookups start together, so that the request batcher can send them as one bulk
/// request, and the chunk's answers are applied in one transaction once all of them are in. A
/// chunk whose lookups without a definitive answer outnumber those with one (a file found or
/// reported gone) ends the probe: whatever made most lookups fail — the server refusing them,
/// the network gone, the bulk request failing — would fail the next chunk's too, so the files
/// not yet asked about are spared unasked and the next relist asks again. A majority, not a
/// single answer, is what lets the probe go on: when only the bulk request fails, every lookup
/// that joined it fails with it but the chunk's lead call, which the batcher sends alone and
/// the server answers, so one answer per chunk would walk every chunk, each one waiting on a
/// failing bulk request under the listing barrier (see [`TRASH_FILE_PROBE_WIDTH`]).
async fn probe_missing_trashed_files(
	conn: &Mutex<Connection>,
	lookup: &impl TrashLookup,
	files: &[(Uuid, StableUuid)],
	spare: &mut Vec<Uuid>,
) -> Result<(), CacheError> {
	let mut chunks = files.chunks(TRASH_FILE_PROBE_WIDTH);
	while let Some(chunk) = chunks.next() {
		let probed =
			futures::future::join_all(chunk.iter().map(|&(uuid, stable_uuid)| async move {
				(uuid, lookup.file_by_stable_uuid(stable_uuid).await)
			}))
			.await;
		let mut alive = Vec::new();
		let mut gone = Vec::new();
		for (uuid, probe) in probed {
			match probe {
				// Spared as well as applied, as the dir probe's answers are; the row spared is
				// the one the upsert writes (see `sql::apply_trashed_file_probes`).
				Ok(head) => {
					debug!("trashed file {uuid} is alive on the server; keeping it");
					alive.push(head);
				}
				// The lineage is permanently gone — an unsent edit's upload target no longer
				// exists, so the marker's promise is undeliverable. Released, or the pending
				// guard would spare this row every round forever: a phantom nothing can drain
				// (the drain skips trashed rows), restore, or delete. The staged bytes stay in
				// the slot until the budget sweep reclaims them. Released on the probed row
				// itself: the stable-scoped clear prefers a live duplicate, which is exactly the
				// row whose marker must survive.
				Err(e) if e.kind() == ErrorKind::FileNotFound => {
					debug!("trashed file {uuid} is permanently gone; leaving it to the sweep");
					gone.push(uuid);
				}
				Err(e) => {
					debug!("could not verify missing trashed file {uuid} ({e}); sparing it");
					spare.push(uuid);
				}
			}
		}
		let definitive = alive.len() + gone.len();
		spare.extend(sql::apply_trashed_file_probes(
			&mut lock_conn(conn),
			alive,
			&gone,
		)?);
		if chunk_ends_probe(definitive, chunk.len() - definitive) {
			let spared_before = spare.len();
			spare.extend(chunks.by_ref().flatten().map(|&(uuid, _)| uuid));
			let unasked = spare.len() - spared_before;
			if unasked > 0 {
				tracing::warn!(
					"only {definitive} lookups of {} missing trashed files got an answer; sparing \
					 the other {unasked} unasked until the next trash listing",
					chunk.len()
				);
			}
			break;
		}
	}
	Ok(())
}

/// Whether a probed chunk ends [`probe_missing_trashed_files`]: when its lookups without a
/// definitive answer outnumber those with one.
fn chunk_ends_probe(definitive: usize, non_definitive: usize) -> bool {
	non_definitive > definitive
}

/// A cached trashed row the fresh trash listing no longer contains, reduced to what probing it
/// takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissingTrashed {
	Dir {
		uuid: Uuid,
		/// See [`DBDir::change_seq`]; what orders the dirs newest-trashed first.
		change_seq: i64,
	},
	File {
		uuid: Uuid,
		stable_uuid: StableUuid,
	},
}

impl From<DBNonRootObject> for MissingTrashed {
	fn from(item: DBNonRootObject) -> Self {
		match item {
			DBNonRootObject::Dir(dir) => Self::Dir {
				uuid: dir.uuid,
				change_seq: dir.change_seq,
			},
			DBNonRootObject::File(file) => Self::File {
				uuid: file.uuid,
				stable_uuid: file.stable_uuid,
			},
		}
	}
}

/// Which of the missing trashed rows [`reconcile_missing_trashed`] asks the
/// server about.
#[derive(Debug, PartialEq, Eq)]
struct TrashProbes {
	/// Every missing file, by its uuid and whole-life id, in the order they came.
	files: Vec<(Uuid, StableUuid)>,
	/// The newest-trashed missing dirs, newest first, at most [`RECONCILE_PROBE_CAP`] of them.
	dirs: Vec<Uuid>,
	/// The missing dirs past the cap, spared from the sweep unasked this round.
	spared_dirs: Vec<Uuid>,
}

/// Splits the missing trashed rows into the probes to make and the dirs to spare.
///
/// Every file is probed: a capped file probe left the newest rows unasked whenever more than the
/// cap went missing at once — an emptied trash stayed on screen for one presentation per
/// [`RECONCILE_PROBE_CAP`] rows. A file's lookup by stable id can be batched, so the probe
/// normally costs about two requests per [`MAX_READ_ITEMS`] files; what bounds it when the
/// lookups go alone is [`probe_missing_trashed_files`], not the number of files planned here.
///
/// Dirs have no bulk lookup, so their cap stays, and it goes to the newest-trashed ones: the
/// rows a user just acted on are the ones they are looking for. The cache keeps no trash time,
/// so the order is `change_seq`, highest first: trashing a row flips its `trashed` column,
/// which always stamps a fresh sequence on it, so the highest sequences are the rows this cache
/// saw trashed (or otherwise change) last. Equal sequences keep the order they came in.
fn plan_trash_probes(missing: impl IntoIterator<Item = MissingTrashed>) -> TrashProbes {
	let mut files = Vec::new();
	let mut dirs = Vec::new();
	for item in missing {
		match item {
			MissingTrashed::Dir { uuid, change_seq } => dirs.push((uuid, change_seq)),
			MissingTrashed::File { uuid, stable_uuid } => files.push((uuid, stable_uuid)),
		}
	}
	dirs.sort_by_key(|&(_, change_seq)| Reverse(change_seq));
	let spared_dirs = dirs
		.split_off(RECONCILE_PROBE_CAP.min(dirs.len()))
		.into_iter()
		.map(|(uuid, _)| uuid)
		.collect();
	TrashProbes {
		files,
		dirs: dirs.into_iter().map(|(uuid, _)| uuid).collect(),
		spared_dirs,
	}
}

/// What [`AuthCacheState::resolve_file_to_download`] found.
enum ToDownload {
	/// The server answered: the file as the cache held it before (if it did), and as it is now.
	Fresh(Option<Box<DBFile>>, DBFile),
	/// The server could not be reached about a file the cache holds a row for.
	Unreachable(DBFile, Box<filen_sdk_rs::error::Error>),
}

/// Whether a failure is the network's — the request never got an answer — rather than the
/// server's. Not an authentication failure, not a not-found, not a server error reply.
fn is_unreachable(kind: ErrorKind) -> bool {
	kind.reached_no_server()
}

/// The complete copy of `file`'s current version in the cache, if there is one: the file in
/// the slot its row's uuid names. See [`AuthCacheState::cached_copy_offline`].
async fn cached_copy(cache_dir: &Path, file: &DBFile) -> std::io::Result<Option<PathBuf>> {
	let name = match &file.meta {
		DBFileMeta::Decoded(meta) => Some(meta.name.as_str()),
		_ => None,
	};
	let path = crate::io::cached_file_path(cache_dir, &file.uuid.to_string(), name);
	match tokio::fs::metadata(&path).await {
		Ok(meta) if meta.is_file() => Ok(Some(path)),
		Ok(_) => Ok(None),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
		Err(e) => Err(e),
	}
}

/// Copies the file `from` to `to`, which must not exist, and syncs it to disk; a copy that fails
/// partway is removed.
fn copy_to_new_file(from: &Path, to: &Path) -> std::io::Result<()> {
	let mut source = std::fs::File::open(from)?;
	let mut target = std::fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(to)?;
	let copied = std::io::copy(&mut source, &mut target).and_then(|_| target.sync_all());
	if copied.is_err() {
		drop(target);
		if let Err(error) = std::fs::remove_file(to) {
			tracing::warn!(
				"Failed to remove a partial copy at {}: {error}",
				to.display()
			);
		}
	}
	copied
}

#[cfg(test)]
mod copy_to_new_file_tests {
	use std::path::PathBuf;

	use super::copy_to_new_file;

	/// A fresh directory of its own under the system's temp directory, removed when dropped.
	struct Scratch(PathBuf);

	impl Scratch {
		fn new(prefix: &str) -> Self {
			let dir = std::env::temp_dir().join(format!("{prefix}-{}", rand::random::<u64>()));
			std::fs::create_dir_all(&dir).unwrap();
			Self(dir)
		}
	}

	impl Drop for Scratch {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	#[test]
	fn copies_into_a_new_file_and_never_over_one() {
		let dir = Scratch::new("filen-copy-new");
		let (from, to) = (dir.0.join("from"), dir.0.join("to"));
		std::fs::write(&from, b"edit").unwrap();
		copy_to_new_file(&from, &to).unwrap();
		assert_eq!(std::fs::read(&to).unwrap(), b"edit");
		std::fs::write(&to, b"kept").unwrap();
		assert_eq!(
			copy_to_new_file(&from, &to).unwrap_err().kind(),
			std::io::ErrorKind::AlreadyExists
		);
		assert_eq!(std::fs::read(&to).unwrap(), b"kept");
	}

	#[test]
	fn a_missing_source_leaves_no_file() {
		let dir = Scratch::new("filen-copy-missing");
		let to = dir.0.join("to");
		assert!(copy_to_new_file(&dir.0.join("gone"), &to).is_err());
		assert!(!to.exists());
	}
}

#[cfg(test)]
mod offline_copy_tests {
	use filen_sdk_rs::cache::open_sqlite_in_memory;
	use filen_types::fs::StableUuid;
	use rusqlite::Connection;

	use super::*;
	use crate::sql::{item::combine_parent, statements::UPSERT_ITEM};

	fn uuid(byte: u8) -> Uuid {
		Uuid::from_bytes([byte; 16])
	}

	fn db() -> Connection {
		let conn = open_sqlite_in_memory().unwrap();
		crate::auth::configure_conn(&conn).unwrap();
		conn.execute_batch(sql::statements::INIT).unwrap();
		conn.execute(
			"INSERT INTO items (uuid, parent, type) VALUES (?1, NULL, 0);",
			[uuid(9)],
		)
		.unwrap();
		conn
	}

	/// A file row with decoded metadata; a second call with a new `uuid_` is a re-mint.
	fn file(conn: &Connection, uuid_: Uuid, name: &str) -> DBFile {
		let mut stmt = conn.prepare_cached(UPSERT_ITEM).unwrap();
		let (id, _, _) = crate::sql::item::upsert_file_item_with_stmts(
			uuid_,
			StableUuid::new_for_test(uuid(2)),
			combine_parent(Some(uuid(9)), false),
			Some(name),
			None,
			&mut stmt,
		)
		.unwrap();
		drop(stmt);
		conn.execute(
			"INSERT OR IGNORE INTO files (id, size, chunks, region, bucket, timestamp, metadata_state)
			VALUES (?1, 0, 0, '', '', 0, 0);",
			[id],
		)
		.unwrap();
		conn.execute(
			"INSERT INTO files_meta (id, name, mime, file_key, file_key_version, modified)
			VALUES (?1, ?2, '', '', 3, 0)
			ON CONFLICT (id) DO UPDATE SET name = excluded.name;",
			rusqlite::params![id, name],
		)
		.unwrap();
		DBFile::select(conn, uuid_).unwrap()
	}

	fn slot(cache_dir: &Path, uuid_: Uuid, name: &str) -> PathBuf {
		let slot = cache_dir.join(uuid_.to_string());
		std::fs::create_dir_all(&slot).unwrap();
		let path = slot.join(name);
		std::fs::write(&path, b"bytes").unwrap();
		path
	}

	fn cache_dir(tag: &str) -> PathBuf {
		let dir = std::env::temp_dir().join(format!("filen-offline-{tag}-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		std::fs::create_dir_all(&dir).unwrap();
		dir
	}

	/// Only a request that never got an answer is the network's; an answer of any kind is the
	/// server's, and is acted on as one.
	#[test]
	fn only_a_transport_failure_is_unreachable() {
		assert!(is_unreachable(ErrorKind::Reqwest));
		// A certificate the verifier rejected never let the request reach the server either.
		assert!(is_unreachable(ErrorKind::TlsVerification));
		for kind in [
			ErrorKind::Unauthenticated,
			ErrorKind::FileNotFound,
			ErrorKind::Server,
			ErrorKind::Response,
			ErrorKind::RetryFailed,
		] {
			assert!(!is_unreachable(kind), "{kind:?} is an answer");
		}
	}

	/// The copy in the slot the row's uuid names is the current version, and is served.
	#[tokio::test]
	async fn the_current_versions_copy_is_served() {
		let conn = db();
		let dir = cache_dir("current");
		let row = file(&conn, uuid(1), "a.txt");
		let path = slot(&dir, uuid(1), "a.txt");

		assert_eq!(cached_copy(&dir, &row).await.unwrap(), Some(path));
		std::fs::remove_dir_all(&dir).unwrap();
	}

	/// After a remote content edit re-minted the uuid, the old slot holds a stale version and is
	/// not served; neither is anything when the cache holds no bytes.
	#[tokio::test]
	async fn a_stale_or_missing_copy_is_not_served() {
		let conn = db();
		let dir = cache_dir("stale");
		file(&conn, uuid(1), "a.txt");
		slot(&dir, uuid(1), "a.txt");
		let reminted = file(&conn, uuid(3), "a.txt");

		assert_eq!(cached_copy(&dir, &reminted).await.unwrap(), None);
		std::fs::remove_dir_all(&dir).unwrap();
	}
}

#[cfg(test)]
mod trash_probe_plan_tests {
	use filen_types::fs::{StableUuid, Uuid};

	use super::{MissingTrashed, RECONCILE_PROBE_CAP, TrashProbes, plan_trash_probes};

	fn uuid(n: u128) -> Uuid {
		Uuid::from_u128(n)
	}

	fn file(n: u128) -> MissingTrashed {
		MissingTrashed::File {
			uuid: uuid(n),
			stable_uuid: StableUuid::new_for_test(uuid(1_000_000 + n)),
		}
	}

	fn dir(n: u128, change_seq: i64) -> MissingTrashed {
		MissingTrashed::Dir {
			uuid: uuid(n),
			change_seq,
		}
	}

	#[test]
	fn every_missing_file_is_probed_however_many_went_missing() {
		// 100 rows in cache order, the newest last — the shape that left the newest unasked
		let plan = plan_trash_probes((1..=100).map(file));
		assert_eq!(plan.files.len(), 100);
		assert_eq!(
			plan.files.last(),
			Some(&(uuid(100), StableUuid::new_for_test(uuid(1_000_100))))
		);
		assert_eq!(plan.dirs, Vec::<Uuid>::new());
		assert_eq!(plan.spared_dirs, Vec::<Uuid>::new());
	}

	#[test]
	fn missing_dirs_past_the_cap_are_spared_and_the_newest_are_probed_first() {
		// change_seq rises with n, so dir 100 is the newest; they come oldest first
		let plan = plan_trash_probes((1..=100).map(|n| dir(n, 10 + i64::try_from(n).unwrap())));
		assert_eq!(RECONCILE_PROBE_CAP, 64);
		assert_eq!(plan.dirs, (37..=100).rev().map(uuid).collect::<Vec<_>>());
		assert_eq!(
			plan.spared_dirs,
			(1..=36).rev().map(uuid).collect::<Vec<_>>()
		);
	}

	#[test]
	fn missing_dirs_within_the_cap_are_all_probed_newest_first() {
		let plan = plan_trash_probes([dir(1, 5), dir(2, 9), dir(3, 7)]);
		assert_eq!(
			plan,
			TrashProbes {
				files: Vec::new(),
				dirs: vec![uuid(2), uuid(3), uuid(1)],
				spared_dirs: Vec::new(),
			}
		);
	}

	#[test]
	fn the_dir_cap_leaves_the_files_alone() {
		let plan = plan_trash_probes(
			(1..=100)
				.map(|n| dir(n, i64::try_from(n).unwrap()))
				.chain((101..=200).map(file)),
		);
		assert_eq!(plan.files.len(), 100);
		assert_eq!(plan.dirs.len(), RECONCILE_PROBE_CAP);
		assert_eq!(plan.dirs.first(), Some(&uuid(100)));
		assert_eq!(plan.spared_dirs.len(), 36);
	}
}

#[cfg(test)]
mod trash_probe_tests {
	use std::{
		borrow::Cow,
		collections::HashSet,
		sync::{
			Mutex,
			atomic::{AtomicUsize, Ordering},
		},
	};

	use chrono::{DateTime, Utc};
	use filen_sdk_rs::{
		ErrorKind,
		cache::open_sqlite_in_memory,
		error::Error as SdkError,
		fs::{dir::RemoteDirectory, file::RemoteFile, file::meta::FileMeta},
	};
	use filen_types::{
		api::v3::bulk::MAX_READ_ITEMS,
		crypto::EncryptedString,
		fs::{ParentUuid, StableUuid, Uuid},
	};
	use rusqlite::Connection;

	use super::{
		RECONCILE_PROBE_CAP, TrashLookup, probe_missing_trashed_files, reconcile_missing_trashed,
	};
	use crate::{
		auth::lock_conn,
		sql::{self, file::DBFile},
	};

	const ROOT: u128 = 9;

	fn uuid(n: u128) -> Uuid {
		Uuid::from_u128(n)
	}

	/// The whole-life id of the file [`trashed_file`] numbers `n`.
	fn stable(n: u128) -> StableUuid {
		StableUuid::new_for_test(uuid(1_000_000 + n))
	}

	fn db() -> Mutex<Connection> {
		let conn = open_sqlite_in_memory().unwrap();
		crate::auth::configure_conn(&conn).unwrap();
		conn.execute_batch(sql::statements::INIT).unwrap();
		conn.execute(
			"INSERT INTO items (uuid, parent, type) VALUES (?1, NULL, 0);",
			[uuid(ROOT)],
		)
		.unwrap();
		Mutex::new(conn)
	}

	fn remote_file(uuid_: Uuid, stable_uuid: StableUuid, parent: ParentUuid) -> RemoteFile {
		RemoteFile {
			uuid: uuid_,
			stable_uuid,
			meta: FileMeta::Encrypted(EncryptedString(Cow::Borrowed("enc-file"))),
			parent,
			size: 3,
			favorited: false,
			region: "de-1".into(),
			bucket: "b".into(),
			timestamp: DateTime::<Utc>::from_timestamp_millis(1_700_000_000_000).unwrap(),
			chunks: 1,
		}
	}

	/// Caches files `1..=n` as trashed, each with a pending-upload marker, and returns them as
	/// the probe takes them.
	fn trashed_files(conn: &Mutex<Connection>, n: u128) -> Vec<(Uuid, StableUuid)> {
		let mut conn = lock_conn(conn);
		(1..=n)
			.map(|i| {
				DBFile::upsert_from_remote(
					&mut conn,
					remote_file(uuid(i), stable(i), ParentUuid::Trash(uuid(ROOT))),
				)
				.unwrap();
				conn.execute(
					"UPDATE items SET pending_upload_at = 1 WHERE uuid = ?1;",
					[uuid(i)],
				)
				.unwrap();
				(uuid(i), stable(i))
			})
			.collect()
	}

	fn pending_markers(conn: &Mutex<Connection>) -> i64 {
		lock_conn(conn)
			.query_row(
				"SELECT COUNT(*) FROM items WHERE pending_upload_at IS NOT NULL;",
				[],
				|row| row.get(0),
			)
			.unwrap()
	}

	fn gone() -> SdkError {
		SdkError::custom(ErrorKind::FileNotFound, "gone")
	}

	fn offline() -> SdkError {
		SdkError::custom(ErrorKind::Reqwest, "offline")
	}

	/// Answers each file lookup with `answer`, counting the lookups; asks about no dirs.
	struct Lookup<F> {
		answer: F,
		asked: AtomicUsize,
	}

	impl<F: Fn(StableUuid) -> Result<RemoteFile, SdkError>> Lookup<F> {
		fn new(answer: F) -> Self {
			Self {
				answer,
				asked: AtomicUsize::new(0),
			}
		}

		fn asked(&self) -> usize {
			self.asked.load(Ordering::SeqCst)
		}
	}

	impl<F: Fn(StableUuid) -> Result<RemoteFile, SdkError>> TrashLookup for Lookup<F> {
		async fn dir(&self, uuid: Uuid) -> Result<RemoteDirectory, SdkError> {
			panic!("no dir is missing in these tests, yet {uuid} was looked up");
		}

		async fn file_by_stable_uuid(
			&self,
			stable_uuid: StableUuid,
		) -> Result<RemoteFile, SdkError> {
			self.asked.fetch_add(1, Ordering::SeqCst);
			(self.answer)(stable_uuid)
		}
	}

	/// Two full chunks and a partial one.
	const MANY: u128 = 2 * MAX_READ_ITEMS as u128 + 500;

	/// The number [`trashed_files`] gave the file with `stable_uuid`, out of [`MANY`].
	fn nth(stable_uuid: StableUuid) -> u128 {
		(1..=MANY).find(|&i| stable(i) == stable_uuid).unwrap()
	}

	#[tokio::test]
	async fn every_chunk_is_asked_about_and_the_gone_files_lose_their_markers() {
		let conn = db();
		let files = trashed_files(&conn, MANY);
		let lookup = Lookup::new(|_| Err(gone()));

		let mut spare = Vec::new();
		probe_missing_trashed_files(&conn, &lookup, &files, &mut spare)
			.await
			.unwrap();

		assert_eq!(lookup.asked(), 2500);
		assert_eq!(spare, Vec::<Uuid>::new());
		assert_eq!(pending_markers(&conn), 0);
	}

	#[tokio::test]
	async fn a_found_file_is_spared_by_its_new_uuid_and_an_unanswered_one_by_its_own() {
		let conn = db();
		let files = trashed_files(&conn, 3);
		// file 1 was restored to the root under a re-minted uuid, file 2 is gone, and the lookup
		// of file 3 never got an answer
		let lookup = Lookup::new(|stable_uuid| {
			if stable_uuid == stable(1) {
				Ok(remote_file(
					uuid(101),
					stable(1),
					ParentUuid::Uuid(uuid(ROOT)),
				))
			} else if stable_uuid == stable(2) {
				Err(gone())
			} else {
				Err(offline())
			}
		});

		let mut spare = Vec::new();
		probe_missing_trashed_files(&conn, &lookup, &files, &mut spare)
			.await
			.unwrap();

		assert_eq!(lookup.asked(), 3);
		assert_eq!(
			spare.into_iter().collect::<HashSet<_>>(),
			HashSet::from([uuid(101), uuid(3)])
		);
		let conn = lock_conn(&conn);
		let restored = DBFile::select(&conn, uuid(101)).unwrap();
		assert_eq!(restored.stable_uuid, stable(1));
		let pending: Vec<(Uuid, bool)> = conn
			.prepare(
				"SELECT uuid, pending_upload_at IS NOT NULL FROM items WHERE type != 0 ORDER BY uuid;",
			)
			.unwrap()
			.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
			.unwrap()
			.collect::<Result<_, _>>()
			.unwrap();
		// file 2's marker is released; file 3's was not touched
		assert_eq!(
			pending,
			vec![(uuid(2), false), (uuid(3), true), (uuid(101), true)]
		);
	}

	#[tokio::test]
	async fn the_answers_of_every_chunk_are_applied_and_spared() {
		let conn = db();
		let files = trashed_files(&conn, MANY);
		// in every chunk, the partial last one included, one file in three was restored under a
		// re-minted uuid, one is gone, and the lookup of one never got an answer
		let restored = |i: u128| uuid(100_000 + i);
		let lookup = Lookup::new(|stable_uuid| {
			let i = nth(stable_uuid);
			match i % 3 {
				0 => Ok(remote_file(
					restored(i),
					stable_uuid,
					ParentUuid::Uuid(uuid(ROOT)),
				)),
				1 => Err(gone()),
				_ => Err(offline()),
			}
		});

		let mut spare = Vec::new();
		probe_missing_trashed_files(&conn, &lookup, &files, &mut spare)
			.await
			.unwrap();

		assert_eq!(lookup.asked(), 2500);
		let spare = spare.into_iter().collect::<HashSet<_>>();
		assert_eq!(spare.len(), 833 + 833);
		assert_eq!(
			spare,
			(1..=MANY)
				.filter_map(|i| match i % 3 {
					0 => Some(restored(i)),
					1 => None,
					_ => Some(uuid(i)),
				})
				.collect::<HashSet<_>>()
		);
		// the gone files' markers are released, the restored and unanswered ones' kept
		assert_eq!(pending_markers(&conn), 833 + 833);
		let conn = lock_conn(&conn);
		for i in [3, 1002, 2001, 2499] {
			let row = DBFile::select(&conn, restored(i)).unwrap();
			assert_eq!(row.stable_uuid, stable(i));
		}
	}

	#[tokio::test]
	async fn a_chunk_without_a_single_answer_ends_the_probe_and_spares_every_file_after_it() {
		let conn = db();
		let files = trashed_files(&conn, MANY);
		let lookup = Lookup::new(|_| Err(offline()));

		let mut spare = Vec::new();
		probe_missing_trashed_files(&conn, &lookup, &files, &mut spare)
			.await
			.unwrap();

		assert_eq!(lookup.asked(), MAX_READ_ITEMS);
		assert_eq!(
			spare.into_iter().collect::<HashSet<_>>(),
			(1..=MANY).map(uuid).collect::<HashSet<_>>()
		);
		assert_eq!(pending_markers(&conn), 2500);
	}

	#[tokio::test]
	async fn a_chunk_answered_for_half_its_files_lets_the_probe_go_on() {
		let conn = db();
		let files = trashed_files(&conn, MANY);
		// every other file is gone, and the lookups of the rest never got an answer: each chunk
		// has as many answers as failures
		let lookup = Lookup::new(|stable_uuid| {
			if nth(stable_uuid).is_multiple_of(2) {
				Err(gone())
			} else {
				Err(offline())
			}
		});

		let mut spare = Vec::new();
		probe_missing_trashed_files(&conn, &lookup, &files, &mut spare)
			.await
			.unwrap();

		assert_eq!(lookup.asked(), 2500);
		assert_eq!(
			spare.into_iter().collect::<HashSet<_>>(),
			(1..=MANY)
				.filter(|i| i % 2 == 1)
				.map(uuid)
				.collect::<HashSet<_>>()
		);
		assert_eq!(pending_markers(&conn), 1250);
	}

	#[tokio::test]
	async fn a_chunk_answered_for_fewer_than_half_its_files_ends_the_probe() {
		let conn = db();
		let files = trashed_files(&conn, MANY);
		// the first 499 files of each chunk are gone, and the lookups of the other 501 never got
		// an answer
		let lookup = Lookup::new(|stable_uuid| {
			if (nth(stable_uuid) - 1) % 1000 < 499 {
				Err(gone())
			} else {
				Err(offline())
			}
		});

		let mut spare = Vec::new();
		probe_missing_trashed_files(&conn, &lookup, &files, &mut spare)
			.await
			.unwrap();

		// the first chunk's answers are applied, and the other chunks were never asked about
		assert_eq!(lookup.asked(), MAX_READ_ITEMS);
		assert_eq!(
			spare.into_iter().collect::<HashSet<_>>(),
			(500..=MANY).map(uuid).collect::<HashSet<_>>()
		);
		assert_eq!(pending_markers(&conn), 2001);
	}

	/// When only the bulk request fails, the batcher's lead call of each chunk, sent alone, is
	/// still answered, and every other lookup of the chunk fails with the bulk request.
	#[tokio::test]
	async fn a_chunk_answered_only_for_its_lead_call_ends_the_probe() {
		let conn = db();
		let files = trashed_files(&conn, MANY);
		let lookup = Lookup::new(|stable_uuid| {
			if (nth(stable_uuid) - 1).is_multiple_of(1000) {
				Err(gone())
			} else {
				Err(offline())
			}
		});

		let mut spare = Vec::new();
		probe_missing_trashed_files(&conn, &lookup, &files, &mut spare)
			.await
			.unwrap();

		assert_eq!(lookup.asked(), MAX_READ_ITEMS);
		assert_eq!(
			spare.into_iter().collect::<HashSet<_>>(),
			(2..=MANY).map(uuid).collect::<HashSet<_>>()
		);
		assert_eq!(pending_markers(&conn), 2499);
	}

	/// More files than [`RECONCILE_PROBE_CAP`] gone from the trash at once leave the cache in one
	/// relist: every one is asked about and none is spared.
	#[tokio::test]
	async fn one_relist_asks_about_every_file_gone_from_the_trash() {
		let conn = db();
		let count = u128::try_from(RECONCILE_PROBE_CAP).unwrap() + 36;
		trashed_files(&conn, count);
		let lookup = Lookup::new(|_| Err(gone()));

		let spare = reconcile_missing_trashed(&conn, &lookup, &[], &[])
			.await
			.unwrap();
		sql::update_trashed_items(
			&mut lock_conn(&conn),
			Vec::<RemoteDirectory>::new(),
			Vec::<RemoteFile>::new(),
			&spare,
		)
		.unwrap();

		assert_eq!(lookup.asked(), 100);
		assert_eq!(spare, Vec::<Uuid>::new());
		assert_eq!(sql::select_trash(&lock_conn(&conn), None).unwrap().len(), 0);
	}
}
