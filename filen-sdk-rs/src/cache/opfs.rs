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
//!   pool. A second tab of the same account therefore fails cache init with
//!   [`ErrorKind::InvalidState`].
//! - There is no shared memory between connections, so the DB cannot use WAL; it keeps SQLite's
//!   rollback journal (see `CacheState::init_db`).
//!
//! Each pool is scoped to one account: its directory is `.filen-sdk-cache-<account>`, so one
//! account's worker never holds the files of another. Each worker registers its own VFS name. The
//! registration lives in SQLite's VFS list, which every worker sharing the module's memory sees,
//! while the pool behind it holds JS objects (the directory handle, the sync access handles) that
//! belong to the worker that created it and cannot be used from another one. A later worker that
//! reused the name would find the earlier worker's registration and fail to register its own.

use std::{cell::Cell, path::Path};

use rusqlite::{
	Connection, OpenFlags,
	ffi::{self, WasmOsCallback},
};
use sqlite_wasm_vfs::sahpool::{OpfsSAHError, OpfsSAHPoolCfgBuilder, OpfsSAHPoolUtil, install};
use uuid::Uuid;
use wasm_bindgen::JsValue;
use web_sys::js_sys::Reflect;

use crate::{Error, ErrorKind, cache::sqlite::open_sqlite_with_flags_and_vfs};

/// A cache worker's OPFS pool, installed and registered with SQLite under a name of its own.
///
/// Dropping it pauses the pool: the VFS is unregistered and every sync access handle, the `.lock`
/// lease included, is closed, so the next worker (in this tab or another) can install it at once.
/// Every connection on the pool has to be closed by then, which is why the worker declares the
/// pool before the cache state that owns the connection.
pub(super) struct CachePool {
	util: OpfsSAHPoolUtil,
	vfs_name: String,
	/// Whether [`Self::open`] ran: the pool serves one connection.
	opened: Cell<bool>,
}

impl CachePool {
	/// Install the pool of `account` on this worker.
	///
	/// Fails with [`ErrorKind::CacheStorageUnavailable`] when this browser context has no usable
	/// OPFS (some private windows and partitioned contexts), and with [`ErrorKind::InvalidState`]
	/// when another context holds the pool.
	pub(super) async fn install(account: Uuid) -> Result<Self, Error> {
		let vfs_name = format!("filen-sdk-cache-{account}-{}", Uuid::new_v4().simple());
		let config = OpfsSAHPoolCfgBuilder::new()
			.vfs_name(&vfs_name)
			.directory(&format!(".filen-sdk-cache-{account}"))
			.build();
		// Not the default VFS: the cache opens its file through this name, and nothing else in the
		// module should land in the pool.
		let util = install::<WasmOsCallback>(&config, false)
			.await
			.map_err(install_error)?;
		Ok(Self {
			util,
			vfs_name,
			opened: Cell::new(false),
		})
	}

	/// Open (creating it if needed) the database `path` in the pool, once per pool: sahpool keeps
	/// SQLite's file locks per connection, so a second connection would write the same file without
	/// coordinating with the first. A second open fails with `SQLITE_MISUSE`.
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

/// The message of the error for a browser context without usable OPFS, whose kind is
/// [`ErrorKind::CacheStorageUnavailable`]. filen-web tells it apart to show that search is
/// unavailable.
const OPFS_UNAVAILABLE: &str = "persistent cache storage is unavailable in this browser context";

/// Map a failed install onto the crate's error.
///
/// `OpfsSAHError` holds a `JsValue`, which is not `Send`, so it cannot be the error's source: its
/// text is carried in the message instead.
fn install_error(error: OpfsSAHError) -> Error {
	match &error {
		OpfsSAHError::NotSupported => {
			Error::custom(ErrorKind::CacheStorageUnavailable, OPFS_UNAVAILABLE)
		}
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
			_ => install_failed(&error),
		},
		// A pool this worker installed already, under this name with another directory, or in
		// this directory under another name. The name is the worker's own and the directory follows
		// from the account, so neither happens unless the cache installs twice in one worker.
		OpfsSAHError::ConfigurationMismatch | OpfsSAHError::DirectoryInUse(_) => Error::custom(
			ErrorKind::Internal,
			format!("the OPFS cache pool is installed in this worker already: {error}"),
		),
		_ => install_failed(&error),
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

fn install_failed(error: &OpfsSAHError) -> Error {
	Error::custom(
		ErrorKind::Internal,
		format!("Failed to install the OPFS SQLite VFS: {error}"),
	)
}

/// The `name` of a JS exception (`DOMException.name`), if it has one.
fn js_error_name(value: &JsValue) -> Option<String> {
	Reflect::get(value, &JsValue::from_str("name"))
		.ok()
		.and_then(|name| name.as_string())
}
