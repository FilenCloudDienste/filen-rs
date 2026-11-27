//! Exclusive named locks across the origin's tabs: Web Locks in the browser, an in-memory fake in
//! the tests. A lock is held until its guard drops, and the browser releases a dead context's.

use crate::Error;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(super) use web::WebLocks;

pub(super) trait Locks {
	/// Releases its lock when dropped.
	type Guard;

	/// The lock `name` if nobody holds it, without waiting.
	async fn try_acquire(&self, name: &str) -> Result<Option<Self::Guard>, Error>;

	/// The lock `name` once it is granted, after every request queued before it. Dropping the
	/// future withdraws the request.
	async fn acquire(&self, name: &str) -> Result<Self::Guard, Error>;

	/// Whether a lock whose name starts with `prefix` is held now, by any context.
	async fn is_held_under(&self, prefix: &str) -> Result<bool, Error>;
}

/// A lock taken while a condition holds, and let go once it stops.
pub(super) enum Wanted<F, G> {
	/// The condition does not hold, or the lock could not be taken.
	Not,
	/// Requested.
	Taking(F),
	Held(G),
}

impl<F: Future<Output = Option<G>> + Unpin, G> Wanted<F, G> {
	/// Request the lock with `take` once the condition holds, `wanted`; let it go, or withdraw
	/// the request, once it stops.
	pub(super) fn set(&mut self, wanted: bool, take: impl FnOnce() -> F) {
		match (wanted, &*self) {
			(true, Self::Not) => *self = Self::Taking(take()),
			(true, Self::Taking(_) | Self::Held(_)) => {}
			(false, _) => *self = Self::Not,
		}
	}

	pub(super) fn is_taking(&self) -> bool {
		matches!(self, Self::Taking(_))
	}

	/// The request, while there is one.
	pub(super) fn taking(&mut self) -> Option<&mut F> {
		match self {
			Self::Taking(request) => Some(request),
			Self::Not | Self::Held(_) => None,
		}
	}

	/// The request's answer: the lock, or `None` if it could not be taken.
	pub(super) fn granted(&mut self, guard: Option<G>) {
		*self = guard.map_or(Self::Not, Self::Held);
	}
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod web {
	use futures::{FutureExt, pin_mut};
	use wasm_bindgen::{JsCast, JsValue, prelude::*};
	use wasm_bindgen_futures::JsFuture;
	use web_sys::{
		AbortController,
		js_sys::{Array, Function, Object, Promise, Reflect},
	};

	use super::Locks;
	use crate::{Error, ErrorKind};

	#[wasm_bindgen]
	extern "C" {
		/// `navigator.locks`. web-sys has it only behind its unstable-API cfg.
		type LockManager;

		#[wasm_bindgen(method, js_name = request)]
		fn request(
			this: &LockManager,
			name: &str,
			options: &Object,
			callback: &Function,
		) -> Promise;

		#[wasm_bindgen(method, js_name = query)]
		fn query(this: &LockManager) -> Promise;
	}

	/// Web Locks on this context's `navigator.locks`.
	pub(in crate::cache::tabs) struct WebLocks {
		manager: LockManager,
	}

	impl WebLocks {
		/// The lock manager of this worker, or an [`ErrorKind::InvalidState`] error in a browser
		/// without one.
		pub(in crate::cache::tabs) fn new() -> Result<Self, Error> {
			let manager = Reflect::get(&web_sys::js_sys::global(), &JsValue::from_str("navigator"))
				.and_then(|navigator| Reflect::get(&navigator, &JsValue::from_str("locks")))
				.ok()
				.filter(|locks| !locks.is_undefined() && !locks.is_null())
				.ok_or_else(|| {
					Error::custom(
						ErrorKind::InvalidState,
						"this browser has no Web Locks, which the cache needs to share its database across tabs",
					)
				})?;
			Ok(Self {
				manager: manager.unchecked_into(),
			})
		}

		async fn request(
			&self,
			name: &str,
			if_available: bool,
		) -> Result<Option<WebLockGuard>, Error> {
			let options = Object::new();
			let controller = AbortController::new().map_err(js_error)?;
			if if_available {
				Reflect::set(&options, &"ifAvailable".into(), &JsValue::TRUE).map_err(js_error)?;
			} else {
				Reflect::set(&options, &"signal".into(), &controller.signal()).map_err(js_error)?;
			}
			let (granted, grant) = tokio::sync::oneshot::channel::<Option<Function>>();
			// The lock is held until the promise the callback returns settles: its resolve
			// function is the guard. Called once, or never for a withdrawn request, whose closure
			// then stays allocated for the worker's life.
			let callback = Closure::once_into_js(move |lock: JsValue| -> Promise {
				if lock.is_null() {
					let _ = granted.send(None);
					return Promise::resolve(&JsValue::UNDEFINED);
				}
				let mut release = None;
				let held = Promise::new(&mut |resolve, _reject| release = Some(resolve));
				if let Some(release) = release
					&& let Err(Some(release)) = granted.send(Some(release))
				{
					// Withdrawn as it was granted: let it go at once.
					let _ = release.call0(&JsValue::UNDEFINED);
				}
				held
			});
			let requested = JsFuture::from(self.manager.request(
				name,
				&options,
				callback.unchecked_ref(),
			))
			.fuse();
			// Dropping this future before the grant withdraws the request.
			let withdraw = AbortOnDrop(Some(controller));
			let grant = grant.fuse();
			pin_mut!(requested, grant);
			let granted = futures::select! {
				granted = grant => granted.map_err(|_| Error::custom(
					ErrorKind::Internal,
					"the Web Lock request ended without calling back",
				))?,
				// A request settles with what its callback returned, so one that settled fine
				// called back first: an `ifAvailable` request for a held lock is answered with
				// `null` and settles at once, and both can be ready in the same poll.
				settled = requested => match settled {
					Ok(_) => grant.now_or_never().and_then(Result::ok).ok_or_else(|| {
						Error::custom(
							ErrorKind::Internal,
							"the Web Lock request settled before its grant",
						)
					})?,
					Err(e) => return Err(js_error(e)),
				},
			};
			withdraw.disarm();
			Ok(granted.map(|release| WebLockGuard { release }))
		}
	}

	impl Locks for WebLocks {
		type Guard = WebLockGuard;

		async fn try_acquire(&self, name: &str) -> Result<Option<WebLockGuard>, Error> {
			self.request(name, true).await
		}

		async fn acquire(&self, name: &str) -> Result<WebLockGuard, Error> {
			self.request(name, false).await?.ok_or_else(|| {
				Error::custom(
					ErrorKind::Internal,
					"a queued Web Lock request was granted no lock",
				)
			})
		}

		async fn is_held_under(&self, prefix: &str) -> Result<bool, Error> {
			// The origin's locks, every context's: `{ held, pending }`, each a list of
			// `{ name, mode, clientId }`.
			let snapshot = JsFuture::from(self.manager.query())
				.await
				.map_err(js_error)?;
			let held = Reflect::get(&snapshot, &"held".into()).map_err(js_error)?;
			if !Array::is_array(&held) {
				return Err(Error::custom(
					ErrorKind::Internal,
					"a Web Lock query listed no held locks",
				));
			}
			Ok(Array::from(&held).iter().any(|lock| {
				Reflect::get(&lock, &"name".into())
					.ok()
					.and_then(|name| name.as_string())
					.is_some_and(|name| name.starts_with(prefix))
			}))
		}
	}

	/// A held Web Lock, released when dropped.
	pub(in crate::cache::tabs) struct WebLockGuard {
		release: Function,
	}

	impl Drop for WebLockGuard {
		fn drop(&mut self) {
			if let Err(e) = self.release.call0(&JsValue::UNDEFINED) {
				tracing::warn!("failed to release a Web Lock: {e:?}");
			}
		}
	}

	/// Aborts a pending lock request when dropped, unless disarmed after its grant.
	struct AbortOnDrop(Option<AbortController>);

	impl AbortOnDrop {
		fn disarm(mut self) {
			self.0 = None;
		}
	}

	impl Drop for AbortOnDrop {
		fn drop(&mut self) {
			if let Some(controller) = self.0.take() {
				controller.abort();
			}
		}
	}

	fn js_error(error: JsValue) -> Error {
		Error::custom(
			ErrorKind::Internal,
			format!("a Web Lock request failed: {error:?}"),
		)
	}
}

#[cfg(test)]
pub(super) mod fake {
	use std::{cell::RefCell, collections::HashSet, rc::Rc};

	use tokio::sync::Notify;

	use super::Locks;
	use crate::Error;

	/// In-memory locks shared by every core in a test.
	#[derive(Clone, Default)]
	pub(in crate::cache::tabs) struct FakeLocks {
		inner: Rc<FakeLocksInner>,
	}

	#[derive(Default)]
	struct FakeLocksInner {
		held: RefCell<HashSet<String>>,
		released: Notify,
	}

	impl FakeLocks {
		pub(in crate::cache::tabs) fn is_held(&self, name: &str) -> bool {
			self.inner.held.borrow().contains(name)
		}
	}

	pub(in crate::cache::tabs) struct FakeGuard {
		locks: FakeLocks,
		name: String,
	}

	impl Drop for FakeGuard {
		fn drop(&mut self) {
			self.locks.inner.held.borrow_mut().remove(&self.name);
			self.locks.inner.released.notify_waiters();
		}
	}

	impl Locks for FakeLocks {
		type Guard = FakeGuard;

		async fn try_acquire(&self, name: &str) -> Result<Option<FakeGuard>, Error> {
			Ok(self
				.inner
				.held
				.borrow_mut()
				.insert(name.to_owned())
				.then(|| FakeGuard {
					locks: self.clone(),
					name: name.to_owned(),
				}))
		}

		async fn acquire(&self, name: &str) -> Result<FakeGuard, Error> {
			loop {
				let released = self.inner.released.notified();
				if let Some(guard) = self.try_acquire(name).await? {
					return Ok(guard);
				}
				released.await;
			}
		}

		async fn is_held_under(&self, prefix: &str) -> Result<bool, Error> {
			Ok(self
				.inner
				.held
				.borrow()
				.iter()
				.any(|name| name.starts_with(prefix)))
		}
	}
}
