//! `JsClient.takeFileTurn` and the `FileTurn` it resolves with: a turn among the client's
//! files-at-once slots for a file another client moves.
//!
//! The desktop app runs some transfers in a second client, its page's wasm one, built with no
//! files-at-once limit. That client asks this one for a turn per file and moves the file once it
//! has it, so one limit and one oldest-first order cover the transfers of both.
//!
//! A turn stands in line with this client's own transfers, at its place from when the call was
//! made, and is held on the commander as a transfer holds its slot, under the call's managed
//! future: a pause gives the slot to the oldest waiting, and a resume takes it back at once, past
//! the limit if others took its place meanwhile, as a transfer's does. The slot is given back once,
//! by whichever comes first: `release()`, an abort of the managed future, or the `FileTurn` being
//! garbage-collected. A paused turn holds no slot, and one aborted while paused ends as it is
//! resumed or released. Before the promise resolves, an abort of either signal leaves the line. A
//! turn held for a page that went away is the host's to release, or to abort: a host that drops
//! its `FileTurn` instead gives the slot back only once the turn is collected.

use std::{convert::Infallible, pin::Pin, sync::Arc};

use napi::{
	Env,
	bindgen_prelude::{Object, PromiseRaw},
};
use napi_derive::napi;
use tokio::sync::oneshot;

use super::{IntoWire, JsClient, Wire, read_managed_future, spawn_promise};
use crate::{
	Error, auth,
	js::{ManagedAbortSignal, ManagedFuture, abort_future},
	network::TransferNet,
	schedule::FileSlots,
};

/// A turn held: the commander task holding its slot gives the slot back once this is dropped,
/// unless an abort of its managed future ended the task already.
#[deny(unsafe_code)]
pub(crate) struct HeldTurn {
	/// The handle of the task, never polled again: dropping it cancels the task.
	_hold: Pin<Box<dyn Send>>,
}

#[deny(unsafe_code)]
impl Wire for HeldTurn {
	type Wire = FileTurn;
}

#[deny(unsafe_code)]
impl IntoWire for HeldTurn {
	fn into_wire(self) -> FileTurn {
		FileTurn(Some(self))
	}
}

/// Takes a turn among `slots` at the place in line of `net`, a file's transfer, under `managed`,
/// and resolves once it has it. The turn is held until the [`HeldTurn`] returned is dropped or
/// `managed` aborts; one dropped before it resolves leaves the line.
#[deny(unsafe_code)]
async fn take_turn(
	slots: Arc<FileSlots>,
	net: TransferNet,
	managed: ManagedFuture,
) -> Result<HeldTurn, Error> {
	let (admitted, on_admitted) = oneshot::channel();
	// Polled here only until the turn is had; the commander's part sees an abort after that.
	let aborted = managed.abort_signal.clone();
	let mut hold = Box::pin(
		managed.into_js_managed_commander_future(move || hold_turn(slots, net, admitted, aborted)),
	);
	tokio::select! {
		biased;
		ended = hold.as_mut() => {
			let Err(error) = ended;
			return Err(error);
		}
		got = on_admitted => if got.is_err() {
			// Dropped unsent: the hold ended, or is ending, with its error.
			let Err(error) = hold.await;
			return Err(error);
		}
	}
	Ok(HeldTurn { _hold: hold })
}

/// The commander's part of a turn: the slot of `net` among `slots`, taken in its turn, which it
/// says through `admitted`, then held until `aborted` aborts or the future is dropped. Polled under
/// its host's pause, as a transfer is, the slot is set aside while it is paused, and an abort
/// meanwhile ends it once it is resumed.
#[deny(unsafe_code)]
async fn hold_turn(
	slots: Arc<FileSlots>,
	net: TransferNet,
	admitted: oneshot::Sender<()>,
	aborted: Option<Arc<ManagedAbortSignal>>,
) -> Result<Infallible, Error> {
	let _slot = net.take_turn(&slots).await;
	// The caller may have stopped waiting; the slot is held all the same until this ends.
	let _ = admitted.send(());
	Err(Error::from(abort_future(aborted).await))
}

/// `takeFileTurn`'s body, outside the `#[napi] impl`: its place in line is taken here, on the JS
/// thread, when the call is made. A managed future the SDK cannot read rejects.
// napi-derive registers the method calling this only outside `cfg(test)`.
#[cfg_attr(test, allow(dead_code))]
#[deny(unsafe_code)]
fn take_file_turn<'env>(
	client: &auth::JsClient,
	env: &'env Env,
	managed_future: Object<'env>,
	async_opts: Option<Object<'env>>,
) -> napi::Result<PromiseRaw<'env, FileTurn>> {
	let managed_future = read_managed_future(&managed_future)?;
	let net = TransferNet::new(None);
	let slots = Arc::clone(client.inner_ref().client().state().file_slots());
	spawn_promise(env, async_opts, async move {
		take_turn(slots, net, managed_future?).await
	})
}

/// A turn among the client's files-at-once slots (see `takeFileTurn`), held until `release` is
/// called, the managed future it was taken under aborts, or this is garbage-collected.
#[napi(js_name = "FileTurn")]
pub(crate) struct FileTurn(Option<HeldTurn>);

#[napi]
impl FileTurn {
	/// Give the turn back now rather than when JS collects this. Idempotent, and a no-op once
	/// the managed future aborted, which gave it back already.
	#[napi(js_name = "release", ts_args_type = "", ts_return_type = "void")]
	pub fn release(&mut self) {
		self.0.take();
	}
}

#[napi]
impl JsClient {
	/// Wait for a turn among the files this client moves at once (`setMaxConcurrentFiles`), in
	/// line with its own transfers from when the call is made, for a file another client moves.
	/// Resolves once the turn is had; it is held until `release` is called, `managedFuture`
	/// aborts, or the `FileTurn` is collected. A pause of `managedFuture` frees the slot for the
	/// oldest waiting, and a resume takes it back at once, past the limit if need be. Its
	/// `interactive` is not read: a turn is always a file's.
	#[napi(
		js_name = "takeFileTurn",
		ts_args_type = "managedFuture: ManagedFuture, asyncOpts_?: { signal: AbortSignal }",
		ts_return_type = "Promise<FileTurn>"
	)]
	pub fn __napi_take_file_turn<'env>(
		&self,
		env: &'env Env,
		managed_future: Object<'env>,
		async_opts: Option<Object<'env>>,
	) -> napi::Result<PromiseRaw<'env, FileTurn>> {
		take_file_turn(&self.0, env, managed_future, async_opts)
	}
}

#[cfg(test)]
mod tests {
	use std::{future::Future, num::NonZeroUsize, task::Context, time::Duration};

	use super::*;
	use crate::{
		ErrorKind,
		js::{ManagedAbortController, PauseSignal},
		network::{PauseClock, polled_with_pause},
	};

	/// A bound on every wait, so that a broken turn fails its test instead of hanging it; the
	/// commander runs on threads of its own.
	const PATIENCE: Duration = Duration::from_secs(10);

	async fn within<F: Future>(what: &str, fut: F) -> F::Output {
		tokio::time::timeout(PATIENCE, fut)
			.await
			.unwrap_or_else(|_| panic!("{what} did not happen"))
	}

	fn slots(cap: usize) -> Arc<FileSlots> {
		Arc::new(FileSlots::new(NonZeroUsize::new(cap)))
	}

	fn unmanaged() -> ManagedFuture {
		ManagedFuture {
			abort_signal: None,
			pause_signal: None,
			interactive: None,
		}
	}

	fn abortable(controller: &ManagedAbortController) -> ManagedFuture {
		ManagedFuture {
			abort_signal: Some(Arc::new(controller.signal())),
			..unmanaged()
		}
	}

	/// Waits until `net` waits in line for its turn.
	async fn queued(net: &TransferNet) {
		let mut changes = net.waiting();
		within("joining the line", async {
			while !net.all_waiting() {
				changes
					.changed()
					.await
					.expect("the transfer holds the sender");
			}
		})
		.await;
	}

	/// A turn taken under `managed`, in line from now on, waiting in the background.
	fn spawn_turn(
		slots: &Arc<FileSlots>,
		managed: ManagedFuture,
	) -> (
		TransferNet,
		tokio::task::JoinHandle<Result<HeldTurn, Error>>,
	) {
		let net = TransferNet::new(None);
		let turn = tokio::spawn(take_turn(Arc::clone(slots), net.clone(), managed));
		(net, turn)
	}

	async fn admitted(
		what: &str,
		turn: tokio::task::JoinHandle<Result<HeldTurn, Error>>,
	) -> HeldTurn {
		within(what, turn)
			.await
			.expect("the turn's task ran")
			.expect("the turn was had")
	}

	#[tokio::test]
	async fn a_turn_stands_in_line_with_the_clients_own_transfers_by_when_it_was_asked_for() {
		let slots = slots(1);
		let first = TransferNet::new(None);
		let moving = first.take_turn(&slots).await;
		let (turn_net, turn) = spawn_turn(&slots, unmanaged());
		queued(&turn_net).await;
		let later = TransferNet::new(None);
		let waiting = tokio::spawn({
			let (slots, later) = (Arc::clone(&slots), later.clone());
			async move { later.take_turn(&slots).await }
		});
		queued(&later).await;

		drop(moving);
		let held = admitted("the turn asked for before the later transfer", turn).await;
		assert!(!waiting.is_finished());
		assert_eq!((slots.running(), slots.queued()), (1, 1));

		drop(held);
		let _later = within("the later transfer's turn", waiting)
			.await
			.expect("the transfer's task ran");
		assert_eq!((slots.running(), slots.queued()), (1, 0));
	}

	#[tokio::test]
	async fn turns_hold_the_limit() {
		let slots = slots(2);
		let first = admitted("the first turn", spawn_turn(&slots, unmanaged()).1).await;
		let _second = admitted("the second turn", spawn_turn(&slots, unmanaged()).1).await;
		let (third_net, third) = spawn_turn(&slots, unmanaged());
		queued(&third_net).await;
		assert_eq!((slots.running(), slots.queued()), (2, 1));

		drop(first);
		let _third = admitted("the third turn", third).await;
		assert_eq!((slots.running(), slots.queued()), (2, 0));
	}

	#[tokio::test]
	async fn an_abort_while_queued_leaves_the_line() {
		let slots = slots(1);
		let held = admitted("the first turn", spawn_turn(&slots, unmanaged()).1).await;
		let controller = ManagedAbortController::new();
		let (aborted_net, aborted) = spawn_turn(&slots, abortable(&controller));
		queued(&aborted_net).await;
		let (next_net, next) = spawn_turn(&slots, unmanaged());
		queued(&next_net).await;

		controller.abort();
		let error = within("the abort", aborted)
			.await
			.expect("the turn's task ran")
			.err()
			.expect("an aborted turn is not had");
		assert_eq!(error.kind(), ErrorKind::Cancelled);

		drop(held);
		let _next = admitted("the turn behind the aborted one", next).await;
		assert_eq!((slots.running(), slots.queued()), (1, 0));
	}

	#[tokio::test]
	async fn an_abort_of_a_held_turn_gives_its_slot_back_once() {
		let slots = slots(1);
		let controller = ManagedAbortController::new();
		let held = admitted(
			"the first turn",
			spawn_turn(&slots, abortable(&controller)).1,
		)
		.await;
		let (next_net, next) = spawn_turn(&slots, unmanaged());
		queued(&next_net).await;

		controller.abort();
		let _next = admitted("the turn behind the aborted one", next).await;
		// Released after the abort, it gives back nothing more.
		let mut turn = FileTurn(Some(held));
		turn.release();
		turn.release();
		assert_eq!((slots.running(), slots.queued()), (1, 0));
	}

	#[tokio::test]
	async fn a_released_turn_gives_its_slot_to_the_next() {
		let slots = slots(1);
		let mut turn = FileTurn(Some(
			admitted("the first turn", spawn_turn(&slots, unmanaged()).1).await,
		));
		let (next_net, next) = spawn_turn(&slots, unmanaged());
		queued(&next_net).await;

		turn.release();
		let _next = admitted("the turn behind the released one", next).await;
		turn.release();
		assert_eq!((slots.running(), slots.queued()), (1, 0));
	}

	#[tokio::test]
	async fn a_dropped_turn_gives_its_slot_to_the_next() {
		let slots = slots(1);
		let held = admitted("the first turn", spawn_turn(&slots, unmanaged()).1).await;
		let (next_net, next) = spawn_turn(&slots, unmanaged());
		queued(&next_net).await;

		drop(held);
		let _next = admitted("the turn behind the dropped one", next).await;
		assert_eq!((slots.running(), slots.queued()), (1, 0));
	}

	#[tokio::test]
	async fn a_paused_turn_gives_its_slot_to_the_next() {
		let slots = slots(1);
		let pause = Arc::new(PauseSignal::new());
		let managed = ManagedFuture {
			pause_signal: Some(Arc::clone(&pause)),
			..unmanaged()
		};
		let _paused = admitted("the first turn", spawn_turn(&slots, managed).1).await;
		let (next_net, next) = spawn_turn(&slots, unmanaged());
		queued(&next_net).await;

		pause.pause();
		let _next = admitted("the turn behind the paused one", next).await;
		assert_eq!((slots.running(), slots.queued()), (1, 0));
	}

	/// The commander's part of a turn under its host's pause, as the commander polls it.
	#[tokio::test]
	async fn a_resumed_turn_moves_on_at_once_past_the_limit() {
		let slots = slots(1);
		let (admitted, mut on_admitted) = oneshot::channel();
		let mut hold = Box::pin(hold_turn(
			Arc::clone(&slots),
			TransferNet::new(None),
			admitted,
			None,
		));
		let mut clock = PauseClock::default();
		let cx = &mut Context::from_waker(std::task::Waker::noop());
		assert!(polled_with_pause(&mut clock, || hold.as_mut().poll(cx)).is_pending());
		assert_eq!(on_admitted.try_recv(), Ok(()));
		assert_eq!(slots.running(), 1);

		clock.set(true);
		assert_eq!(slots.running(), 0);
		let next = TransferNet::new(None)
			.take_turn(&slots)
			.await
			.expect("a file's transfer takes a slot");
		assert_eq!(slots.running(), 1);

		clock.set(false);
		assert_eq!(slots.running(), 2);
		drop((hold, next));
		assert_eq!(slots.running(), 0);
	}
}
