//! The socket's napi exports: `JsClient.addEventListener`, which takes a listener object the
//! macros cannot read, `JsClient.isSocketConnected`, and the `ListenerHandle` class it returns.
//!
//! The listener becomes one [`Listener`], its `onEvent` read and bound on the JS thread when the
//! call is made. The socket task hands it each event without waiting on JS: the event is queued
//! (NonBlocking, on an unbounded queue) and converted to its JS form on the JS thread, in the
//! order the socket received the events. The threadsafe function is weak, so a listener never
//! keeps Node's event loop alive.
//!
//! The listener stays registered while its `ListenerHandle` lives: `uniffiDestroy` removes it at
//! once, as does the handle being garbage-collected, and the listener's threadsafe function is
//! released with it. Its last event is `Unsubscribed`, which the removal sends it, after any
//! still queued for the JS thread.

use std::borrow::Cow;

use napi::{
	Env,
	bindgen_prelude::{FunctionRef, Object, PromiseRaw},
};

use super::events::SocketEvent;
use crate::{
	auth,
	js::napi::{IntoWire, Listener, ListenerCall, Wire, bound_method, spawn_promise},
	runtime::do_on_commander,
	socket::{self, events::DecryptedSocketEvent, traits::EventListenerCallback},
};

/// One event for the listener's `onEvent`.
struct SocketEventCall(SocketEvent);

impl ListenerCall for SocketEventCall {
	type Methods = FunctionRef<<SocketEvent as Wire>::Wire, ()>;

	fn bind(listener: &Object<'_>) -> napi::Result<Self::Methods> {
		bound_method(listener, "onEvent")
	}

	fn call(self, env: &Env, on_event: &Self::Methods) -> napi::Result<()> {
		// `call`, not `apply`: it takes a throw out of the environment and returns it, where a
		// pending one would end the process as an uncaught exception.
		on_event.borrow_back(env)?.call(self.0.into_wire())
	}
}

/// The SDK's callback for `listener`: each event converted off the socket task's borrow and
/// queued for the JS thread, without waiting on it.
fn event_callback(listener: Listener<SocketEventCall>) -> EventListenerCallback {
	Box::new(move |event: &DecryptedSocketEvent<'_>| {
		listener.send(SocketEventCall(event.into()));
	})
}

impl Wire for socket::ListenerHandle {
	type Wire = class::ListenerHandle;
}

impl IntoWire for socket::ListenerHandle {
	fn into_wire(self) -> class::ListenerHandle {
		class::ListenerHandle(Some(self))
	}
}

/// `addEventListener`'s body, outside the module whose `#[napi] impl` needs the `unsafe_code`
/// allow: as uniffi's, it resolves once the socket is connected (or its authentication failed).
/// A listener without a callable `onEvent` throws napi's own error synchronously.
// napi-derive registers the method calling this only outside `cfg(test)`.
#[cfg_attr(test, allow(dead_code))]
fn add_event_listener<'env>(
	client: &auth::JsClient,
	env: &'env Env,
	listener: Object<'env>,
	events_types: Option<Vec<String>>,
	async_opts: Option<Object<'env>>,
) -> napi::Result<PromiseRaw<'env, class::ListenerHandle>> {
	let listener = Listener::<SocketEventCall>::new(env, listener)?;
	let client = client.inner();
	spawn_promise(env, async_opts, async move {
		do_on_commander(move || async move {
			client
				.add_event_listener(
					event_callback(listener),
					events_types.map(|types| types.into_iter().map(Cow::Owned).collect()),
				)
				.await
		})
		.await
	})
}

// napi-derive's generated FFI glue (the raw N-API calls of each item's callback) lands in this
// module, which holds nothing but the napi items forwarding to plain Rust.
#[allow(unsafe_code)]
mod class {
	use napi::{
		Env,
		bindgen_prelude::{Object, PromiseRaw},
	};
	use napi_derive::napi;

	use super::add_event_listener;
	use crate::{js::napi::JsClient, socket};

	/// Handle to a registered WebSocket event listener. The listener is unregistered when
	/// `uniffiDestroy` is called or the handle is garbage-collected.
	#[napi(js_name = "ListenerHandle")]
	pub struct ListenerHandle(pub(super) Option<socket::ListenerHandle>);

	#[napi]
	impl ListenerHandle {
		/// Unregister the listener now rather than when JS collects this handle. Idempotent.
		#[napi(js_name = "uniffiDestroy", ts_args_type = "", ts_return_type = "void")]
		pub fn uniffi_destroy(&mut self) {
			self.0.take();
		}
	}

	#[napi]
	impl JsClient {
		/// Register `listener` for the socket's events, all of them or the `eventsTypes` named,
		/// opening the socket if no listener has. Resolves once the socket is connected.
		/// `listener.onEvent` is called on the JS thread, in the order the events arrived, until
		/// the returned handle is destroyed or collected.
		#[napi(
			js_name = "addEventListener",
			ts_args_type = "listener: SocketEventListener, eventsTypes: Array<string> | undefined, asyncOpts_?: { signal: AbortSignal }",
			ts_return_type = "Promise<ListenerHandle>"
		)]
		pub fn __napi_add_event_listener<'env>(
			&self,
			env: &'env Env,
			listener: Object<'env>,
			events_types: Option<Vec<String>>,
			async_opts: Option<Object<'env>>,
		) -> napi::Result<PromiseRaw<'env, ListenerHandle>> {
			add_event_listener(&self.0, env, listener, events_types, async_opts)
		}

		/// Whether the socket is connected now.
		#[napi(
			js_name = "isSocketConnected",
			ts_args_type = "",
			ts_return_type = "boolean"
		)]
		pub fn __napi_is_socket_connected(&self) -> bool {
			self.0.inner_ref().is_socket_connected()
		}
	}
}

#[cfg(test)]
mod tests {
	use chrono::DateTime;
	use filen_types::fs::Uuid;

	use super::*;
	use crate::{
		js::napi::{FromWire, listener_test_support::recording},
		socket::js::events::{ContactEvent, ContactRequestReceived, ContactSocketEvent},
	};

	type EventWire = <SocketEvent as Wire>::Wire;
	type ContactEventWire = <ContactEvent as Wire>::Wire;

	#[test]
	fn events_are_queued_in_the_order_the_socket_hands_them_over() {
		let (listener, sent) = recording::<SocketEventCall>();
		let callback = event_callback(listener);

		callback(&DecryptedSocketEvent::AuthSuccess);
		callback(&DecryptedSocketEvent::Reconnecting);
		callback(&DecryptedSocketEvent::Unsubscribed);

		let tags = sent
			.lock()
			.unwrap()
			.drain(..)
			.map(|SocketEventCall(event)| match event.into_wire() {
				EventWire::AuthSuccess => "AuthSuccess",
				EventWire::Reconnecting => "Reconnecting",
				EventWire::Unsubscribed => "Unsubscribed",
				_ => "other",
			})
			.collect::<Vec<_>>();
		assert_eq!(tags, ["AuthSuccess", "Reconnecting", "Unsubscribed"]);
	}

	#[test]
	fn a_contact_request_crosses_as_ubrns_tagged_union() {
		let event = SocketEvent::Contact(ContactSocketEvent {
			inner: ContactEvent::ContactRequestReceived(ContactRequestReceived {
				uuid: Uuid::from_u128(1),
				sender_id: u64::MAX,
				sender_email: "a@example.com".to_owned(),
				sender_avatar: None,
				sender_nick_name: "A".to_owned(),
				sent_timestamp: DateTime::from_timestamp_millis(1_700_000_000_123).unwrap(),
			}),
			contact_message_id: 3,
		});

		let EventWire::Contact { inner: (contact,) } = event.into_wire() else {
			panic!("not a Contact event");
		};
		assert_eq!(u64::from_wire(contact.contact_message_id).unwrap(), 3);
		let ContactEventWire::ContactRequestReceived { inner: (request,) } = contact.inner;
		assert_eq!(request.uuid, "00000000-0000-0000-0000-000000000001");
		assert_eq!(u64::from_wire(request.sender_id).unwrap(), u64::MAX);
		assert_eq!(request.sender_email, "a@example.com");
		assert_eq!(request.sender_avatar, None);
		assert_eq!(request.sender_nick_name, "A");
		assert_eq!(
			i64::from_wire(request.sent_timestamp).unwrap(),
			1_700_000_000_123
		);
	}
}
