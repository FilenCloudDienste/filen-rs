//! The wasm cache DB in OPFS, through the `sqlite-wasm-vfs` sahpool VFS.
//!
//! sahpool keeps a pool of files in the origin private file system and holds a
//! `FileSystemSyncAccessHandle` on each of them, so SQLite reads and writes them synchronously.
//! The cache DB and its rollback journal live in that pool and survive a reload; the startup
//! resync reconciles them with the drive.
//!
//! What this relies on:
//! - Sync access handles exist only in a dedicated worker. The cache worker is one
//!   ([`crate::runtime::spawn_async`]), and it installs the pool before it opens its connection.
//! - The handles are exclusive. While one worker holds the pool, no other context (a second tab,
//!   a second worker) can open it. sahpool also holds a `.lock` file in the pool directory for its
//!   whole lifetime, which fails a second context fast instead of letting it build a disjoint
//!   pool. The tabs of an account therefore share one owner of the pool (see `cache::tabs`).
//! - There is no shared memory between connections, so the DB cannot use WAL; it keeps SQLite's
//!   rollback journal (see `CacheState::init_db`).
//!
//! Each pool is scoped to one account: its directory is `.filen-sdk-cache-<account>` (see
//! `cache::tabs`'s `storage`, which also names the purge marks kept beside it), so one
//! account's worker never holds the files of another. Each worker registers its own VFS name. The
//! registration lives in SQLite's VFS list, which every worker sharing the module's memory sees,
//! while the pool behind it holds JS objects (the directory handle, the sync access handles) that
//! belong to the worker that created it and cannot be used from another one. A later worker that
//! reused the name would find the earlier worker's registration and fail to register its own.

use std::{cell::Cell, path::Path, time::Duration};

use rusqlite::{
	Connection, OpenFlags,
	ffi::{self, WasmOsCallback},
};
use sqlite_wasm_rs::vfs::VfsFilesManager;
use sqlite_wasm_vfs::sahpool::{OpfsSAHError, OpfsSAHPoolCfgBuilder, OpfsSAHPoolUtil, install};
use uuid::Uuid;
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;
use web_sys::js_sys::{AsyncIterator, Function, IteratorNext, Object, Promise, Reflect, global};

use crate::{
	Error, ErrorKind,
	cache::{
		sqlite::open_sqlite_with_flags_and_vfs,
		tabs::{Root, pool_dir},
	},
	clock::{Instant, sleep},
};

/// How many files the pool has room for. sahpool's default of 6 leaves four beside the cache DB and
/// its rollback journal, and building the secondary indexes with TEMP in a file
/// ([`ensure_secondary_indexes`](crate::cache::CacheState::ensure_secondary_indexes)) opens more:
/// the sort's run file, a second one when it merges more runs than one pass takes, and a TEMP
/// database or statement journal beside them. The first resyncs of 800k items that measured that
/// build ran with 10. A pool installed with fewer grows to this as it is installed.
const POOL_CAPACITY: usize = 10;

/// A cache worker's OPFS pool, installed and registered with SQLite under a name of its own.
///
/// Pausing it, or dropping it, unregisters the VFS and closes every sync access handle, the `.lock`
/// lease included, so the next worker (in this tab or another) can install it at once. Every
/// connection on the pool has to be closed by then, which is why the worker declares the pool
/// before the cache state that owns the connection. A worker that hands the cache over pauses its
/// pool and keeps it ([`PausedPool`]), and resumes it should the cache come back to it: sahpool
/// lets a worker install one pool per directory, so a second install of the account's would be
/// refused.
pub(super) struct CachePool {
	util: OpfsSAHPoolUtil,
	vfs_name: String,
	/// Whether [`Self::open`] ran: the pool serves one connection.
	opened: Cell<bool>,
}

impl CachePool {
	/// Install the pool of `account` on this worker.
	///
	/// The worker installs it once it holds the account's owner lock (see `cache::tabs`), so a
	/// pool still in use belongs to the previous owner, whose sync access handles the browser has
	/// yet to release: the install is retried, backing off from 50 ms to 1 s, for up to `budget`.
	///
	/// With `clear`, every file the pool holds is deleted as it is installed, as
	/// [`purge`](Self::purge) deletes them, without reading what they hold: a pool whose files
	/// sahpool cannot read (a slot header it rejects) installs then, empty, where it fails
	/// otherwise.
	///
	/// Fails with [`ErrorKind::CacheStorageUnavailable`] when this browser context has no usable
	/// OPFS (some private windows and partitioned contexts), and with [`ErrorKind::InvalidState`]
	/// when the pool is still held after `budget`.
	pub(super) async fn install(
		account: Uuid,
		budget: Duration,
		clear: bool,
	) -> Result<Self, Error> {
		let vfs_name = format!("filen-sdk-cache-{account}-{}", Uuid::new_v4().simple());
		let config = OpfsSAHPoolCfgBuilder::new()
			.vfs_name(&vfs_name)
			.directory(&pool_dir(account))
			.clear_on_init(clear)
			.initial_capacity(POOL_CAPACITY)
			.build();
		// Not the default VFS: the cache opens its file through this name, and nothing else in the
		// module should land in the pool.
		let util = while_busy(budget, || install::<WasmOsCallback>(&config, false)).await?;
		Ok(Self {
			util,
			vfs_name,
			opened: Cell::new(false),
		})
	}

	/// Release the pool's files, for the next owner to install; its connection has to be closed.
	/// [`open`](Self::open) may run again once the pool is [resumed](PausedPool::resume).
	///
	/// Fails, handing the pool back still holding its files, when sahpool refuses: a file still
	/// open, or the VFS not unregistered.
	pub(super) fn pause(self) -> Result<PausedPool, (Self, Error)> {
		match self.util.pause() {
			Ok(()) => Ok(PausedPool(self)),
			Err(error) => {
				let error = Error::custom(
					ErrorKind::Internal,
					format!(
						"failed to release the OPFS cache pool {}: {error}",
						self.vfs_name
					),
				);
				Err((self, error))
			}
		}
	}

	/// Delete every file the pool holds, the cache DB and its journal among them, keeping the
	/// pool's empty slots for the next DB; its connection has to be closed. Truncated to their
	/// headers, the slots hold nothing of the account's. The owner epoch stored in the DB goes with
	/// it, so the next owner's rests on the clock alone, as after a schema wipe (see
	/// `claim_owner_epoch`).
	pub(super) fn purge(&self) -> Result<(), Error> {
		self.util.clear().map_err(|error| {
			Error::custom(
				ErrorKind::Internal,
				format!(
					"failed to delete the OPFS cache pool {}: {error}",
					self.vfs_name
				),
			)
		})
	}

	/// Open (creating it if needed) the database `path` in the pool, once per pool: sahpool keeps
	/// SQLite's file locks per connection, so a second connection would write the same file without
	/// coordinating with the first. A second open before the pool is [paused](Self::pause) fails
	/// with `SQLITE_MISUSE`.
	pub(super) fn open(&self, path: &Path) -> rusqlite::Result<Connection> {
		if self.opened.replace(true) {
			return Err(rusqlite::Error::SqliteFailure(
				ffi::Error::new(ffi::SQLITE_MISUSE),
				Some(format!(
					"the OPFS cache pool {} already serves a connection",
					self.vfs_name
				)),
			));
		}
		// The flags `Connection::open` uses.
		open_sqlite_with_flags_and_vfs(path, OpenFlags::default(), &self.vfs_name)
	}
}

impl Drop for CachePool {
	fn drop(&mut self) {
		if let Err(error) = self.util.pause() {
			tracing::warn!(
				"failed to release the OPFS cache pool {}: {error}",
				self.vfs_name
			);
		}
	}
}

/// A [`CachePool`] whose files are released, for another worker to install.
pub(super) struct PausedPool(CachePool);

impl PausedPool {
	/// Take the pool back, retried for up to `budget` as [`CachePool::install`] is. Its DB may be
	/// [opened](CachePool::open) again.
	pub(super) async fn resume(self, budget: Duration) -> Result<CachePool, Error> {
		while_busy(budget, || self.0.util.resume()).await?;
		let pool = self.0;
		pool.opened.set(false);
		Ok(pool)
	}
}

/// Check that this browser context has OPFS with sync access handles, before the worker joins the
/// election for the account's owner lock. A tab without them cannot own the cache, and the tabs it
/// shares its locks with (a private window's) cannot either: as a follower it would answer its tab
/// and see the cause only once promoted, or as an owner that never answers. It fails at once
/// instead, with the error [`CachePool::install`] would give.
///
/// `navigator.storage.getDirectory()` has to resolve and `FileSystemFileHandle` has to have
/// `createSyncAccessHandle`. Fails with [`ErrorKind::CacheStorageUnavailable`] when either is
/// missing or `getDirectory()` rejects, whatever its error: WebKit rejects it with an
/// `UnknownError` in a private or ephemeral context, where Chromium and Firefox give a
/// `SecurityError`.
pub(super) async fn preflight() -> Result<(), Error> {
	let sync_access = property(
		&global(),
		&[
			"FileSystemFileHandle",
			"prototype",
			"createSyncAccessHandle",
		],
	)
	.is_some_and(|create| create.is_function());
	if !sync_access {
		return Err(install_error(OpfsSAHError::NotSupported));
	}
	root_directory().await.map(drop)
}

/// `navigator.storage.getDirectory()`, the origin's OPFS root. Fails as [`preflight`] does.
async fn root_directory() -> Result<Directory, Error> {
	let get_directory = property(&global(), &["navigator", "storage"]).and_then(|storage| {
		let get_directory = Reflect::get(&storage, &JsValue::from_str("getDirectory")).ok()?;
		Some((storage, get_directory.dyn_into::<Function>().ok()?))
	});
	let Some((storage, get_directory)) = get_directory else {
		return Err(install_error(OpfsSAHError::NotSupported));
	};
	let root = get_directory
		.call0(&storage)
		.and_then(|promise| promise.dyn_into::<Promise>());
	match root {
		Ok(promise) => JsFuture::from(promise).await.map(JsCast::unchecked_into),
		Err(error) => Err(error),
	}
	.map_err(|value| opfs_error(GET_ROOT, value))
}

/// The operation that fails when `navigator.storage.getDirectory()` rejects, here and in sahpool's
/// install, which names it the same.
const GET_ROOT: &str = "get OPFS root";

#[wasm_bindgen]
extern "C" {
	/// A `FileSystemDirectoryHandle`, which web-sys has only behind features the crate leaves off.
	type Directory;

	#[wasm_bindgen(method, catch, js_name = getFileHandle)]
	fn get_file_handle(this: &Directory, name: &str, options: &Object) -> Result<Promise, JsValue>;

	#[wasm_bindgen(method, catch, js_name = removeEntry)]
	fn remove_entry(this: &Directory, name: &str, options: &Object) -> Result<Promise, JsValue>;

	/// An async iterator over the names of the directory's entries.
	#[wasm_bindgen(method, catch)]
	fn keys(this: &Directory) -> Result<AsyncIterator, JsValue>;
}

/// The origin's OPFS root, reachable from any worker and the page alike: it needs no sync access
/// handle, only the async API.
pub(super) struct OpfsRoot(Directory);

impl OpfsRoot {
	/// The root of this context's OPFS. Fails with [`ErrorKind::CacheStorageUnavailable`] where
	/// this browser context has none, or refuses it storage access.
	pub(super) async fn open() -> Result<Self, Error> {
		root_directory().await.map(Self)
	}
}

impl Root for OpfsRoot {
	async fn names(&self) -> Result<Vec<String>, Error> {
		let error = |value| opfs_error("list OPFS root", value);
		let keys = self.0.keys().map_err(error)?;
		let mut names = Vec::new();
		loop {
			let next = JsFuture::from(keys.next().map_err(error)?)
				.await
				.map_err(error)?
				.unchecked_into::<IteratorNext>();
			if next.done() {
				return Ok(names);
			}
			match next.value().as_string() {
				Some(name) => names.push(name),
				None => {
					return Err(Error::custom(
						ErrorKind::Internal,
						"an OPFS directory listed an entry with no name",
					));
				}
			}
		}
	}

	async fn create_file(&self, name: &str) -> Result<(), Error> {
		let options = Object::new();
		Reflect::set(&options, &"create".into(), &JsValue::TRUE)
			.map_err(|value| opfs_error("create OPFS file", value))?;
		let created = match self.0.get_file_handle(name, &options) {
			Ok(promise) => JsFuture::from(promise).await.map(drop),
			Err(error) => Err(error),
		};
		created.map_err(|value| opfs_error("create OPFS file", value))
	}

	async fn remove(&self, name: &str) -> Result<(), Error> {
		let options = Object::new();
		Reflect::set(&options, &"recursive".into(), &JsValue::TRUE)
			.map_err(|value| opfs_error("remove OPFS entry", value))?;
		let removed = match self.0.remove_entry(name, &options) {
			Ok(promise) => JsFuture::from(promise).await.map(drop),
			Err(error) => Err(error),
		};
		match removed {
			Err(value) if js_error_name(&value).as_deref() == Some("NotFoundError") => Ok(()),
			removed => removed.map_err(|value| opfs_error("remove OPFS entry", value)),
		}
	}
}

/// Map a failed OPFS call onto the crate's error, as [`install_error`] maps a failed install.
fn opfs_error(operation: &'static str, value: JsValue) -> Error {
	storage_error(
		&OpfsSAHError::Opfs {
			operation,
			message: js_error_text(&value),
			value,
		},
		"failed to access the OPFS cache storage",
	)
}

/// The value at `path` under `value`, if each step is an object that has it.
fn property(value: &JsValue, path: &[&str]) -> Option<JsValue> {
	path.iter().try_fold(value.clone(), |value, key| {
		Reflect::get(&value, &JsValue::from_str(key))
			.ok()
			.filter(|value| !value.is_undefined() && !value.is_null())
	})
}

/// The `name: message` of a JS exception, or its text when it has neither.
fn js_error_text(value: &JsValue) -> String {
	let message = Reflect::get(value, &JsValue::from_str("message"))
		.ok()
		.and_then(|message| message.as_string());
	match (js_error_name(value), message) {
		(Some(name), Some(message)) => format!("{name}: {message}"),
		(_, Some(message)) => message,
		_ => value.as_string().unwrap_or_else(|| format!("{value:?}")),
	}
}

/// The message of the error for a browser context without usable OPFS, whose kind is
/// [`ErrorKind::CacheStorageUnavailable`]. filen-web tells it apart to show that search is
/// unavailable.
const OPFS_UNAVAILABLE: &str = "persistent cache storage is unavailable in this browser context";

/// Run `attempt` until it succeeds, or fails on anything but a sync access handle held elsewhere,
/// backing off from 50 ms to 1 s for up to `budget`.
async fn while_busy<T, F>(budget: Duration, mut attempt: impl FnMut() -> F) -> Result<T, Error>
where
	F: Future<Output = Result<T, OpfsSAHError>>,
{
	let give_up = Instant::now() + budget;
	let mut backoff = Duration::from_millis(50);
	loop {
		match attempt().await {
			Ok(value) => return Ok(value),
			Err(error) if is_busy(&error) && Instant::now() + backoff < give_up => {
				sleep(backoff).await;
				backoff = (backoff * 2).min(Duration::from_secs(1));
			}
			Err(error) => return Err(install_error(error)),
		}
	}
}

/// Whether an install failed on a sync access handle held elsewhere, the `.lock` lease first.
///
/// On the name alone, as [`held_elsewhere`] decides it, so an `InvalidStateError` that means
/// something else is retried too, for the whole budget, before it fails.
fn is_busy(error: &OpfsSAHError) -> bool {
	matches!(error, OpfsSAHError::Opfs { value, .. }
		if js_error_name(value).as_deref().is_some_and(held_elsewhere))
}

/// Map a failed install onto the crate's error.
fn install_error(error: OpfsSAHError) -> Error {
	storage_error(&error, "Failed to install the OPFS SQLite VFS")
}

/// Map a failed install or OPFS call onto the crate's error, a failure with no kind of its own
/// onto [`ErrorKind::Internal`] with `failed` before its text.
///
/// `OpfsSAHError` holds a `JsValue`, which is not `Send`, so it cannot be the error's source: its
/// text is carried in the message instead.
fn storage_error(error: &OpfsSAHError, failed: &str) -> Error {
	match error {
		OpfsSAHError::NotSupported => {
			Error::custom(ErrorKind::CacheStorageUnavailable, OPFS_UNAVAILABLE)
		}
		// The origin's OPFS root is out of reach, so this context has no OPFS, whatever the
		// rejection's name: WebKit's private and ephemeral contexts give an `UnknownError`.
		OpfsSAHError::Opfs {
			operation: GET_ROOT,
			..
		} => Error::custom(
			ErrorKind::CacheStorageUnavailable,
			format!("{OPFS_UNAVAILABLE}: {error}"),
		),
		OpfsSAHError::Opfs { value, .. } => match js_error_name(value).as_deref() {
			// The browser refuses this context storage access.
			Some("SecurityError" | "NotAllowedError") => Error::custom(
				ErrorKind::CacheStorageUnavailable,
				format!("{OPFS_UNAVAILABLE}: {error}"),
			),
			// A sync access handle in the pool, the `.lock` lease first, is held elsewhere.
			Some(name) if held_elsewhere(name) => Error::custom(
				ErrorKind::InvalidState,
				format!("the cache database is in use by another tab: {error}"),
			),
			_ => internal(error, failed),
		},
		// A pool this worker installed already, under this name with another directory, or in
		// this directory under another name. The name is the worker's own and the directory follows
		// from the account, so neither happens unless the cache installs twice in one worker.
		OpfsSAHError::ConfigurationMismatch | OpfsSAHError::DirectoryInUse(_) => Error::custom(
			ErrorKind::Internal,
			format!("the OPFS cache pool is installed in this worker already: {error}"),
		),
		_ => internal(error, failed),
	}
}

/// Whether a `DOMException` named `name` says a sync access handle is held elsewhere: Chromium
/// and Firefox name it `NoModificationAllowedError`, WebKit `InvalidStateError`.
///
/// `InvalidStateError` is a generic name: on any browser it can also mean, say, a handle that was
/// closed under the call. Its message differs between browsers and is not specified, so nothing
/// tells the two apart, and such a failure reads as the database being in use by another tab.
fn held_elsewhere(name: &str) -> bool {
	matches!(name, "NoModificationAllowedError" | "InvalidStateError")
}

fn internal(error: &OpfsSAHError, failed: &str) -> Error {
	Error::custom(ErrorKind::Internal, format!("{failed}: {error}"))
}

/// The `name` of a JS exception (`DOMException.name`), if it has one.
fn js_error_name(value: &JsValue) -> Option<String> {
	Reflect::get(value, &JsValue::from_str("name"))
		.ok()
		.and_then(|name| name.as_string())
}
