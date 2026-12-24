use std::{
	borrow::Cow,
	panic::{AssertUnwindSafe, catch_unwind},
	str::FromStr,
};

use filen_types::serde::rsa::RsaDerPublicKey;
use rsa::PublicKey;
use tokio::sync::{
	mpsc::{self, UnboundedSender},
	oneshot,
};

use crate::{Error, job::JobControl, js::ManagedFuture};

#[cfg(feature = "uniffi")]
uniffi::use_remote_type!(filen_types::filen_types::fs::UuidStr);

#[cfg(feature = "uniffi")]
uniffi::use_remote_type!(filen_types::uuid::Uuid);

/// UniFFI names a custom type after the identifier it is declared with, and the bindings ship
/// this one as `RsaPublicKey`, rsa's name for the key before 0.10.
#[cfg(feature = "uniffi")]
type RsaPublicKey = PublicKey;

#[cfg(feature = "uniffi")]
uniffi::custom_type!(RsaPublicKey, String, {
	remote,
	lower: |key: &RsaPublicKey| RsaDerPublicKey(Cow::Borrowed(&key)).to_string(),
	try_lift: |s: &str| {
		RsaDerPublicKey::from_str(&s).map(|k| k.0.into_owned()).map_err(|e| uniffi::deps::anyhow::anyhow!("failed to parse RSA public key from string: {}", e))
	},
});

/// Delivers items to `handler` on a single dedicated thread in the exact order they were sent.
///
/// UniFFI foreign callbacks must run off the async runtime (a slow implementation must not stall
/// the cache, the search engine or a copy), but dispatching each invocation with its own
/// `spawn_blocking` gave NO ordering guarantee — two back-to-back items could land on different
/// pool threads and run reversed (e.g. `ResyncProgress::Finished` before the final `Listing`, or a
/// stale search snapshot delivered last). One channel with one consumer restores emission order
/// while keeping the foreign call off the runtime. A plain thread (not a runtime task) hosts the
/// consumer, so `blocking_recv` is valid and no ambient Tokio runtime is required at the call
/// site. Dropping every returned sender ends the consumer, which then resolves the returned
/// receiver: every item sent by then has been handled. A foreign callback that throws panics here
/// (UniFFI makes it so) and loses its own item, none of those after it.
pub(crate) fn spawn_ordered_dispatch<T, F>(
	mut handler: F,
) -> (UnboundedSender<T>, oneshot::Receiver<()>)
where
	T: Send + 'static,
	F: FnMut(T) + Send + 'static,
{
	let (sender, mut receiver) = mpsc::unbounded_channel::<T>();
	let (done, handled) = oneshot::channel();
	crate::runtime::spawn(move || {
		while let Some(item) = receiver.blocking_recv() {
			if catch_unwind(AssertUnwindSafe(|| handler(item))).is_err() {
				tracing::error!("a foreign callback threw; what it was called with was lost");
			}
		}
		let _ = done.send(());
	});
	(sender, handled)
}

/// Runs the future `call` builds around the sender of a [`spawn_ordered_dispatch`] of `deliver`,
/// and returns its output once everything it sent was delivered: no callback comes after the call
/// it belongs to settled. `call` ends the wait by dropping the sender, clones included, as its
/// future ends.
pub(crate) async fn with_ordered_dispatch<D, Fut>(
	deliver: impl FnMut(D) + Send + 'static,
	call: impl FnOnce(UnboundedSender<D>) -> Fut,
) -> Fut::Output
where
	D: Send + 'static,
	Fut: Future,
{
	let (sender, delivered) = spawn_ordered_dispatch(deliver);
	let output = call(sender).await;
	let _ = delivered.await;
	output
}

impl ManagedFuture {
	/// Runs `job` as [`into_js_managed_commander_job`](Self::into_js_managed_commander_job)
	/// does, handing it a channel whose items reach `deliver` in the order they were sent, on
	/// the ordered dispatch thread (a foreign callback may block). Resolves once the job has
	/// ended and everything it sent was delivered. Waiting for the callbacks is no part of the
	/// job, so a cancel's grace never cuts off a report already made.
	pub(crate) async fn into_ordered_job<D, T, F, Fut>(
		self,
		deliver: impl FnMut(D) + Send + 'static,
		job: F,
	) -> Result<T, Error>
	where
		D: Send + 'static,
		F: FnOnce(UnboundedSender<D>, JobControl) -> Fut + Send + 'static,
		Fut: Future<Output = Result<T, Error>> + Send + 'static,
		T: Send + 'static,
	{
		with_ordered_dispatch(deliver, |sender| {
			self.into_js_managed_commander_job(move |control| job(sender, control))
		})
		.await
	}
}

#[cfg(test)]
mod tests {
	use std::{
		pin::pin,
		sync::Arc,
		task::{Context, Poll, Wake, Waker},
	};

	use super::*;

	/// Tells the test thread each time the future it polls by hand is woken.
	struct WakeSignal(std::sync::mpsc::Sender<()>);

	impl Wake for WakeSignal {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}

		fn wake_by_ref(self: &Arc<Self>) {
			// the test may already have its result and stopped listening
			let _ = self.0.send(());
		}
	}

	/// The ordered dispatch task must deliver every item to the foreign handler in the exact
	/// order it was sent — the whole point of replacing per-call `spawn_blocking`, which could
	/// reorder back-to-back items across pool threads — and say when it has handled them all.
	#[test]
	fn ordered_dispatch_preserves_emission_order() {
		let (out_tx, out_rx) = std::sync::mpsc::channel::<u64>();
		let (sender, handled) = spawn_ordered_dispatch(move |i: u64| {
			out_tx.send(i).expect("test receiver still alive");
		});
		for i in 0..1000u64 {
			sender.send(i).expect("dispatch consumer alive");
		}
		// Closing the channel lets the consumer drain, then signal.
		drop(sender);
		futures::executor::block_on(handled).expect("the consumer signals once drained");
		let received: Vec<u64> = out_rx.try_iter().collect();
		assert_eq!(received, (0..1000).collect::<Vec<u64>>());
	}

	/// A callback that throws once must not cost the app the errors reported after it.
	#[test]
	fn a_handler_that_panics_loses_that_item_only() {
		let (out_tx, out_rx) = std::sync::mpsc::channel::<u64>();
		let (sender, handled) = spawn_ordered_dispatch(move |i: u64| {
			assert_ne!(i, 1, "the callback throws");
			out_tx.send(i).expect("test receiver still alive");
		});
		for i in 0..4 {
			sender.send(i).expect("dispatch consumer alive");
		}
		drop(sender);
		futures::executor::block_on(handled).expect("the consumer signals once drained");
		assert_eq!(out_rx.try_iter().collect::<Vec<u64>>(), [0, 2, 3]);
	}

	/// A job's result waits for every callback it sent, however slow the foreign side is: an
	/// app taking the result as the end of the job never gets a callback after it.
	#[test]
	fn an_ordered_job_resolves_once_everything_it_sent_was_delivered() {
		let (open_gate, gate) = std::sync::mpsc::channel::<()>();
		let (start, started) = oneshot::channel::<()>();
		let (delivered_tx, delivered) = std::sync::mpsc::channel::<u64>();
		let managed = ManagedFuture {
			abort_signal: None,
			pause_signal: None,
			interactive: None,
		};
		let job = managed.into_ordered_job(
			move |i: u64| {
				// the first callback blocks, as a slow foreign one would
				if i == 0 {
					gate.recv().expect("the test opens the gate");
				}
				delivered_tx.send(i).expect("the test still listens");
			},
			move |sender, _control| async move {
				started.await.expect("the test starts the job");
				for i in 0..100 {
					sender.send(i).expect("the dispatch thread is alive");
				}
				Ok::<_, Error>(7)
			},
		);
		let (woken_tx, woken) = std::sync::mpsc::channel();
		let waker = Waker::from(Arc::new(WakeSignal(woken_tx)));
		let mut cx = Context::from_waker(&waker);
		let mut job = pin!(job);

		assert!(
			job.as_mut().poll(&mut cx).is_pending(),
			"the job waits to be started"
		);
		start.send(()).expect("the job waits for its start");
		// the job's end wakes the call, which then waits on the callback the gate holds
		woken.recv().expect("the job's end wakes the call");
		assert!(
			job.as_mut().poll(&mut cx).is_pending(),
			"the result waits for the blocked callback"
		);
		open_gate
			.send(())
			.expect("the first callback waits on the gate");
		let result = loop {
			woken.recv().expect("each step of the call wakes it");
			if let Poll::Ready(result) = job.as_mut().poll(&mut cx) {
				break result;
			}
		};
		assert_eq!(result.expect("the job's own result"), 7);
		assert_eq!(
			delivered.try_iter().collect::<Vec<u64>>(),
			(0..100).collect::<Vec<_>>()
		);
	}
}
