//! The channels tabs talk over: BroadcastChannel in the browser, an in-memory fake in the tests.
//!
//! A message posted on a port reaches every OTHER port open on the same name, in this worker or
//! another, never the poster itself, as BroadcastChannel delivers.

use tokio::sync::mpsc::UnboundedReceiver;

use crate::Error;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(super) use web::BroadcastBus;

pub(super) trait Bus {
	type Port: Port;

	/// Open a port on the channel `name`. One that does not `listen` only posts: nothing sent
	/// to the channel is kept for it.
	fn open(&self, name: &str, listen: bool) -> Result<Self::Port, Error>;
}

pub(super) trait Port {
	fn post(&self, bytes: &[u8]);

	/// What other ports posted, in order. Read only on a port that listens: one that does not is
	/// closed from the start.
	fn inbox(&mut self) -> &mut UnboundedReceiver<Vec<u8>>;
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod web {
	use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
	use wasm_bindgen::{JsCast, prelude::Closure};
	use web_sys::{BroadcastChannel, MessageEvent, js_sys::Uint8Array};

	use super::{Bus, Port};
	use crate::{Error, ErrorKind};

	/// BroadcastChannel, which reaches every context of the origin's storage partition.
	pub(in crate::cache::tabs) struct BroadcastBus;

	impl Bus for BroadcastBus {
		type Port = BroadcastPort;

		fn open(&self, name: &str, listen: bool) -> Result<BroadcastPort, Error> {
			let channel = BroadcastChannel::new(name).map_err(|e| {
				Error::custom(
					ErrorKind::InvalidState,
					format!("failed to open the cache's BroadcastChannel {name}: {e:?}"),
				)
			})?;
			let (sender, inbox) = unbounded_channel();
			let on_message = listen.then(|| {
				let on_message =
					Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| match event
						.data()
						.dyn_into::<Uint8Array>()
					{
						Ok(bytes) => {
							let _ = sender.send(bytes.to_vec());
						}
						Err(_) => tracing::debug!("ignoring a non-binary cache bus message"),
					});
				channel.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
				on_message
			});
			Ok(BroadcastPort {
				channel,
				inbox,
				_on_message: on_message,
			})
		}
	}

	pub(in crate::cache::tabs) struct BroadcastPort {
		channel: BroadcastChannel,
		inbox: UnboundedReceiver<Vec<u8>>,
		/// Kept alive for as long as the channel may call it.
		_on_message: Option<Closure<dyn FnMut(MessageEvent)>>,
	}

	impl Port for BroadcastPort {
		fn post(&self, bytes: &[u8]) {
			// A copy outside the shared wasm memory, which a structured clone cannot take.
			if let Err(e) = self.channel.post_message(&Uint8Array::from(bytes)) {
				tracing::warn!("failed to post on the cache bus: {e:?}");
			}
		}

		fn inbox(&mut self) -> &mut UnboundedReceiver<Vec<u8>> {
			&mut self.inbox
		}
	}

	impl Drop for BroadcastPort {
		fn drop(&mut self) {
			self.channel.set_onmessage(None);
			self.channel.close();
		}
	}
}

#[cfg(test)]
pub(super) mod fake {
	use std::{cell::RefCell, collections::HashMap, rc::Rc};

	use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

	use super::{Bus, Port};
	use crate::Error;

	/// Every port open on each name, by id.
	type Ports = HashMap<String, Vec<(u64, UnboundedSender<Vec<u8>>)>>;

	/// An in-memory bus every core in a test shares, with a switch that loses messages.
	#[derive(Clone, Default)]
	pub(in crate::cache::tabs) struct FakeBus {
		inner: Rc<RefCell<FakeBusInner>>,
	}

	#[derive(Default)]
	struct FakeBusInner {
		ports: Ports,
		next_id: u64,
		/// Messages posted on a channel of this name are lost while set.
		lose: Option<String>,
	}

	impl FakeBus {
		/// Lose every message posted on `name` until [`deliver_all`](Self::deliver_all).
		pub(in crate::cache::tabs) fn lose_on(&self, name: &str) {
			self.inner.borrow_mut().lose = Some(name.to_owned());
		}

		pub(in crate::cache::tabs) fn deliver_all(&self) {
			self.inner.borrow_mut().lose = None;
		}
	}

	impl Bus for FakeBus {
		type Port = FakePort;

		fn open(&self, name: &str, listen: bool) -> Result<FakePort, Error> {
			let (sender, inbox) = unbounded_channel();
			let mut inner = self.inner.borrow_mut();
			let id = inner.next_id;
			inner.next_id += 1;
			if listen {
				inner
					.ports
					.entry(name.to_owned())
					.or_default()
					.push((id, sender));
			}
			Ok(FakePort {
				bus: self.clone(),
				name: name.to_owned(),
				id,
				inbox,
			})
		}
	}

	pub(in crate::cache::tabs) struct FakePort {
		bus: FakeBus,
		name: String,
		id: u64,
		inbox: UnboundedReceiver<Vec<u8>>,
	}

	impl Port for FakePort {
		fn post(&self, bytes: &[u8]) {
			let inner = self.bus.inner.borrow();
			if inner.lose.as_deref() == Some(self.name.as_str()) {
				return;
			}
			for (id, sender) in inner.ports.get(&self.name).into_iter().flatten() {
				if *id != self.id {
					let _ = sender.send(bytes.to_vec());
				}
			}
		}

		fn inbox(&mut self) -> &mut UnboundedReceiver<Vec<u8>> {
			&mut self.inbox
		}
	}

	impl Drop for FakePort {
		fn drop(&mut self) {
			let mut inner = self.bus.inner.borrow_mut();
			if let Some(ports) = inner.ports.get_mut(&self.name) {
				ports.retain(|(id, _)| *id != self.id);
			}
		}
	}
}
