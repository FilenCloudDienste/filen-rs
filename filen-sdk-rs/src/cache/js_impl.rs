//! FFI exposure of the cache's configuration surface, for UniFFI (mobile), wasm (web) and napi
//! (desktop).
//!
//! Owned MIRROR types converted from the core enums (the core
//! [`CacheMessage`] carries payloads that cannot cross the boundary — raw `rusqlite::Error`s and
//! full `RemoteFile`/`RemoteDirectory` conversion-failure records — so errors are flattened to
//! display strings). On UniFFI the listener is a `with_foreign` trait whose every invocation is
//! `spawn_blocking`'d off the runtime; on wasm it is a `js_sys::Function` fed by a channel pump
//! on the calling thread (the socket-listener pattern), since a JS function can never leave its
//! thread. On napi it is the listener object, called through a weak threadsafe function bound to
//! it. Method bodies ship to the commander thread via `do_on_commander`.

use std::path::PathBuf;
#[cfg(feature = "uniffi")]
use std::sync::Arc;

use filen_macros::js_type;
use filen_types::fs::Uuid;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen::JsValue;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use crate::cache::tabs::{PageState, report_page_state};

#[cfg(feature = "uniffi")]
use crate::js::spawn_ordered_dispatch;
#[cfg(any(feature = "uniffi", all(target_family = "wasm", target_os = "unknown")))]
use crate::{Error, auth::JsClient};
use crate::{
	cache::{CacheMessage, ResyncProgress},
	runtime::do_on_commander,
};

/// FFI mirror of [`CacheMessage`] (see its docs for the full semantics of each variant).
/// Delivery is BEST-EFFORT on every platform (messages can drop under load): treat each message
/// as a fresh snapshot, never as a delta to accumulate.
#[js_type(export, no_deser, tagged, napi)]
pub enum CacheStatusMessage {
	/// Mirror of [`CacheMessage::Error`]: non-fatal worker errors, flattened to display strings
	/// (the structured payloads cannot cross the FFI boundary; definitive failures still arrive
	/// structurally as `Result`s on the calls that caused them).
	Errors { errors: Vec<String> },
	/// Mirror of [`CacheMessage::SyncRootsDeleted`]: these roots were deleted server-side and
	/// dropped from the active set — re-add them to resume syncing.
	SyncRootsDeleted { roots: Vec<Uuid> },
	/// Mirror of [`CacheMessage::ResyncProgress`].
	ResyncProgress { progress: ResyncProgressMessage },
}

/// FFI mirror of [`ResyncProgress`] (see its docs for the resync lifecycle and the
/// worker-global attribution caveats). `root_index`/`root_count` are widened from `usize`.
#[js_type(export, no_deser, tagged, napi)]
pub enum ResyncProgressMessage {
	Started {
		roots: Vec<Uuid>,
	},
	Listing {
		root: Uuid,
		root_index: u64,
		root_count: u64,
		bytes_downloaded: u64,
		total_bytes: Option<u64>,
	},
	Applying,
	Finished {
		converged: bool,
	},
}

impl From<CacheMessage> for CacheStatusMessage {
	fn from(message: CacheMessage) -> Self {
		match message {
			CacheMessage::Error(errors) => Self::Errors {
				errors: errors.iter().map(ToString::to_string).collect(),
			},
			CacheMessage::SyncRootsDeleted(roots) => Self::SyncRootsDeleted { roots },
			CacheMessage::ResyncProgress(progress) => Self::ResyncProgress {
				progress: progress.into(),
			},
		}
	}
}

impl From<ResyncProgress> for ResyncProgressMessage {
	fn from(progress: ResyncProgress) -> Self {
		match progress {
			ResyncProgress::Started { roots } => Self::Started { roots },
			ResyncProgress::Listing {
				root,
				root_index,
				root_count,
				bytes_downloaded,
				total_bytes,
			} => Self::Listing {
				root,
				root_index: root_index as u64,
				root_count: root_count as u64,
				bytes_downloaded,
				total_bytes,
			},
			ResyncProgress::Applying => Self::Applying,
			ResyncProgress::Finished { converged } => Self::Finished { converged },
		}
	}
}

/// Receives every status-message batch the cache worker emits (see [`CacheStatusMessage`]).
/// Registered ONCE via [`JsClient::configure_cache`] and reused across worker restarts.
/// Invocations are dispatched with `spawn_blocking`, so a slow foreign implementation cannot
/// stall the cache.
#[cfg(feature = "uniffi")]
#[uniffi::export(with_foreign)]
pub trait CacheStatusListener: Send + Sync {
	fn on_messages(&self, messages: Vec<CacheStatusMessage>);
}

#[cfg(feature = "uniffi")]
#[uniffi::export]
impl JsClient {
	/// Pre-warm the cache: store the SQLite DB path and the global status listener on the
	/// client. PURE STORAGE — no worker spawns, no file is opened and no network I/O happens
	/// until the first sync root is added — and the configuration survives worker restarts, so
	/// call this once early (e.g. at app startup right after login).
	///
	/// Errors with `InvalidState` if a cache worker is currently live; reconfiguring is allowed
	/// once every sync-root handle is dropped or the cache is flushed.
	pub async fn configure_cache(
		&self,
		cache_path: String,
		status_listener: Arc<dyn CacheStatusListener>,
	) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			// Funnel every batch through one ordered dispatch task: the foreign call still runs
			// off the runtime, but batches are delivered in emission order. Per-batch
			// spawn_blocking gave no ordering guarantee (e.g. `Finished` overtaking the final
			// `Listing`).
			let (sender, _) = spawn_ordered_dispatch(move |messages: Vec<CacheStatusMessage>| {
				status_listener.on_messages(messages);
			});
			this.configure_cache(PathBuf::from(cache_path), move |messages| {
				let messages: Vec<CacheStatusMessage> =
					messages.into_iter().map(Into::into).collect();
				let _ = sender.send(messages);
			})
			.await
		})
		.await
	}
}

/// What the page is doing, for [`JsClient::set_cache_page_state`]: one value per page lifecycle
/// event the page forwards.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[js_type(import, wasm_all)]
pub enum CachePageState {
	/// `visibilitychange` to `visible`.
	Visible,
	/// `visibilitychange` to `hidden`.
	Hidden,
	/// `pagehide` with `persisted` false: the page is being unloaded.
	Pagehide,
	/// `pagehide` with `persisted` true: the page goes into the back/forward cache.
	PagehidePersisted,
	/// `pageshow`, a page from the back/forward cache among them.
	Pageshow,
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
impl From<CachePageState> for PageState {
	fn from(state: CachePageState) -> Self {
		match state {
			CachePageState::Visible | CachePageState::Pageshow => Self::Visible,
			CachePageState::Hidden | CachePageState::Pagehide => Self::Hidden,
			CachePageState::PagehidePersisted => Self::Cached,
		}
	}
}

#[filen_macros::js_exports]
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")]
impl JsClient {
	/// Tell the cache what the page is doing. The cache runs in a worker, which hears none of the
	/// page's lifecycle events, so the page forwards each `visibilitychange`, `pagehide` and
	/// `pageshow` here. The tab that holds the account's cache database hands it over to another
	/// of the account's tabs when its page goes into the back/forward cache, or stays hidden for
	/// 5 s while another tab uses the cache, though never in the first 30 s after it took the
	/// cache; its own searches keep working through the tab that takes over. A tab whose page is
	/// in the back/forward cache does not take the cache over until it is shown again. The state
	/// is the page's, shared by every client in it; a page that never calls this counts as
	/// visible, and keeps the cache while it is open.
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "setCachePageState")]
	pub fn set_cache_page_state(&self, state: CachePageState) {
		report_page_state(state.into());
	}

	/// Delete the cache's persisted database, for a logout: nothing of the account stays in the
	/// browser's storage. The purge is recorded in OPFS first, so if no tab can carry it out now
	/// (this one closes, the tab holding the database goes first), the next tab to open the
	/// account's cache deletes it before it reads it. The tab that holds it stops it, deletes it and
	/// hands it over, and the account's tabs still searching, this one among them, go on with an
	/// empty cache, which the next tab to hold it resyncs. Resolves once the database is deleted.
	/// Works without `configureCache`; fails with `CacheStorageUnavailable` where the browser
	/// context has no usable OPFS, and with `InvalidState` once the tab holding the database has
	/// shown no progress for ten minutes, the purge still recorded for the next tab. Opening an account's cache also deletes those of other accounts
	/// that no tab has open.
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "purgeCache")]
	pub async fn purge_cache(&self) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.purge_cache().await }).await
	}

	/// Pre-warm the cache: store the DB name and the global status listener on the client.
	/// PURE STORAGE — the worker starts with the first sync root. Its SQLite DB, `cache_path`,
	/// lives in OPFS, in a pool of the account's own, so it survives a reload and the startup
	/// resync reconciles it with the drive. The account's tabs share it: one tab's worker holds it
	/// and serves the others, which forward their searches to it and get its status messages
	/// too, and another takes over when that tab goes, or hands it over as its page is hidden (see
	/// `setCachePageState`). Where the browser context has no usable OPFS (some private
	/// windows), the first sync root fails with `CacheStorageUnavailable`.
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "configureCache")]
	pub async fn configure_cache(
		&self,
		cache_path: String,
		#[wasm_bindgen(unchecked_param_type = "(messages: CacheStatusMessage[]) => void")]
		status_listener: web_sys::js_sys::Function,
	) -> Result<(), Error> {
		// The JS function can never leave this thread: the Send closure stored in the cache
		// config only forwards mirrors over a channel, and this pump (owning the function)
		// serializes + invokes on the calling thread — the socket-listener pattern.
		let (sender, mut receiver) =
			tokio::sync::mpsc::unbounded_channel::<Vec<CacheStatusMessage>>();
		crate::runtime::spawn_local(async move {
			while let Some(messages) = receiver.recv().await {
				let serializer = serde_wasm_bindgen::Serializer::new()
					.serialize_maps_as_objects(true)
					.serialize_large_number_types_as_bigints(true);
				let _ = status_listener.call1(
					&JsValue::UNDEFINED,
					&serde::Serialize::serialize(&messages, &serializer)
						.expect("failed to serialize cache status messages (should be impossible)"),
				);
			}
		});

		let this = self.inner();
		do_on_commander(move || async move {
			this.configure_cache_mirrored(PathBuf::from(cache_path), move |messages| {
				let _ = sender.send(messages);
			})
			.await
		})
		.await
	}
}

#[cfg(feature = "napi")]
mod napi_impl {
	use napi::{
		Env, Status,
		bindgen_prelude::{Function, JsObjectValue, Object, PromiseRaw},
		threadsafe_function::ThreadsafeFunctionCallMode,
	};

	use super::{CacheStatusMessage, PathBuf, do_on_commander};
	use crate::js::napi::{IntoWire, Wire, spawn_promise};

	/// `configureCache`'s body, outside the module whose `#[napi] impl` needs the `unsafe_code`
	/// allow. A listener without a callable `onMessages` throws napi's own error synchronously.
	// napi-derive registers the method calling this only outside `cfg(test)`.
	#[cfg_attr(test, allow(dead_code))]
	fn configure_cache<'env>(
		client: &crate::auth::JsClient,
		env: &'env Env,
		cache_path: String,
		status_listener: Object<'env>,
		async_opts: Option<Object<'env>>,
	) -> napi::Result<PromiseRaw<'env, ()>> {
		let on_messages: Function<'env, Vec<<CacheStatusMessage as Wire>::Wire>, ()> =
			status_listener.get_named_property("onMessages")?;
		// ubrn calls `onMessages` as a method of the listener, so `this` is bound to it. Weak: a
		// configured cache never keeps Node's event loop alive.
		let listener = on_messages
			.bind(status_listener)?
			.build_threadsafe_function()
			.weak::<true>()
			.build()?;
		let this = client.inner();
		spawn_promise(env, async_opts, async move {
			do_on_commander(move || async move {
				this.configure_cache(PathBuf::from(cache_path), move |messages| {
					let batch: Vec<_> = messages
						.into_iter()
						.map(|message| CacheStatusMessage::from(message).into_wire())
						.collect();
					// Non-blocking calls on an unbounded queue run on the JS thread in the order
					// they were made, so no ordered dispatch task is needed here (the uniffi twin
					// needs one). A listener that throws is logged instead of becoming an uncaught
					// exception, which would end the process.
					let status = listener.call_with_return_value(
						batch,
						ThreadsafeFunctionCallMode::NonBlocking,
						|result, _| {
							if let Err(e) = result {
								tracing::warn!("cache status listener threw: {e}");
							}
							Ok(())
						},
					);
					// `Closing`: the Node environment is gone, so nobody is left to tell.
					if status != Status::Ok && status != Status::Closing {
						tracing::warn!("cache status batch not delivered: {status}");
					}
				})
				.await
			})
			.await
		})
	}

	// napi-derive's generated FFI glue (the raw N-API calls of the method's callback) lands in
	// this module, which holds nothing but the napi impl forwarding to `configure_cache`.
	#[allow(unsafe_code)]
	mod class {
		use napi::{
			Env,
			bindgen_prelude::{Object, PromiseRaw},
		};
		use napi_derive::napi;

		use super::configure_cache;
		use crate::js::napi::JsClient;

		#[napi]
		impl JsClient {
			/// Pre-warm the cache: store the SQLite DB path and the global status listener on
			/// the client. PURE STORAGE — no worker spawns, no file is opened and no network I/O
			/// happens until the first sync root is added — and the configuration survives
			/// worker restarts, so call this once early (e.g. at app startup right after login).
			///
			/// Errors with `InvalidState` if a cache worker is currently live; reconfiguring is
			/// allowed once every sync-root handle is dropped or the cache is flushed.
			#[napi(
				js_name = "configureCache",
				ts_args_type = "cachePath: string, statusListener: CacheStatusListener, asyncOpts_?: { signal: AbortSignal }",
				ts_return_type = "Promise<void>"
			)]
			// napi-derive accepts only `pub` methods; the class they belong to is `pub(crate)`.
			#[allow(unreachable_pub)]
			pub fn __napi_configure_cache<'env>(
				&self,
				env: &'env Env,
				cache_path: String,
				status_listener: Object<'env>,
				async_opts: Option<Object<'env>>,
			) -> napi::Result<PromiseRaw<'env, ()>> {
				configure_cache(&self.0, env, cache_path, status_listener, async_opts)
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use uuid::Uuid;

	use super::*;
	use crate::{ErrorKind, cache::CacheError, error::FilenSdkError};

	#[test]
	fn cache_messages_map_to_their_ffi_mirrors() {
		let uuid = Uuid::new_v4();

		let errors =
			CacheStatusMessage::from(CacheMessage::Error(vec![CacheError::Serialization(
				"boom".to_string(),
			)]));
		let CacheStatusMessage::Errors { errors } = errors else {
			panic!("expected Errors, got {errors:?}");
		};
		assert_eq!(errors.len(), 1);
		assert!(errors[0].contains("boom"), "got {:?}", errors[0]);

		let deleted = CacheStatusMessage::from(CacheMessage::SyncRootsDeleted(vec![uuid]));
		let CacheStatusMessage::SyncRootsDeleted { roots } = deleted else {
			panic!("expected SyncRootsDeleted, got {deleted:?}");
		};
		assert_eq!(roots, vec![uuid]);
	}

	/// A sync root refused for memory reaches JS as its display string, which names the root and the
	/// refusal.
	#[test]
	fn a_listing_refused_for_memory_maps_to_its_display_string() {
		let uuid = Uuid::from_u128(7);
		let message = CacheStatusMessage::from(CacheMessage::Error(vec![
			CacheError::SyncRootListingRefused {
				uuid,
				error: FilenSdkError::custom(ErrorKind::InsufficientMemory, "response too large"),
			},
		]));
		let CacheStatusMessage::Errors { errors } = message else {
			panic!("expected Errors, got {message:?}");
		};
		assert_eq!(
			errors,
			[format!(
				"sync root {uuid} could not be listed: Error of kind InsufficientMemory: context: response too large"
			)]
		);
	}

	#[test]
	fn resync_progress_maps_field_for_field() {
		let uuid = Uuid::new_v4();

		let started = ResyncProgressMessage::from(ResyncProgress::Started { roots: vec![uuid] });
		assert!(
			matches!(started, ResyncProgressMessage::Started { ref roots } if *roots == vec![uuid])
		);

		let listing = ResyncProgressMessage::from(ResyncProgress::Listing {
			root: uuid,
			root_index: 3,
			root_count: 7,
			bytes_downloaded: 42,
			total_bytes: Some(100),
		});
		let ResyncProgressMessage::Listing {
			root,
			root_index,
			root_count,
			bytes_downloaded,
			total_bytes,
		} = listing
		else {
			panic!("expected Listing, got {listing:?}");
		};
		assert_eq!(root, uuid);
		assert_eq!(root_index, 3);
		assert_eq!(root_count, 7);
		assert_eq!(bytes_downloaded, 42);
		assert_eq!(total_bytes, Some(100));

		assert!(matches!(
			ResyncProgressMessage::from(ResyncProgress::Applying),
			ResyncProgressMessage::Applying
		));
		assert!(matches!(
			ResyncProgressMessage::from(ResyncProgress::Finished { converged: true }),
			ResyncProgressMessage::Finished { converged: true }
		));
	}
}
