//! A future its host pauses.

use std::{
	pin::Pin,
	task::{Context, Poll},
};

use futures::Stream;
use tokio::sync::watch;
use tokio_stream::wrappers::WatchStream;

use super::{PauseClock, polled_with_pause};

/// A future its host pauses by a signal, `true` while paused: the file slots it took are set
/// aside meanwhile, and its transfers charge the time to no budget. A task spawned off it runs on
/// by itself, so each needs a `Pausable` of its own (see [`host_pause`](super::host_pause)).
#[pin_project::pin_project]
pub(crate) struct Pausable<F> {
	#[pin]
	fut: F,
	/// `None` when no host can pause the future, or none can any more.
	#[pin]
	signal: Option<WatchStream<bool>>,
	clock: PauseClock,
	/// Whether it is polled on while paused, once it started.
	drains: bool,
	started: bool,
}

impl<F> Pausable<F> {
	/// `fut`, not polled while paused, wherever it stands.
	pub(crate) fn new(fut: F, mut signal: Option<watch::Receiver<bool>>) -> Self {
		let changes = signal.clone().map(WatchStream::new);
		if let Some(signal) = &mut signal {
			// so that the first poll takes the value it starts at
			signal.mark_changed();
		}
		Self {
			fut,
			signal: changes,
			clock: PauseClock {
				signal,
				..PauseClock::default()
			},
			drains: false,
			started: false,
		}
	}

	/// `fut`, one of the many tasks a call moves its files on: it does not start while paused, but
	/// once started it is polled on. Stopped amid their requests, a few such tasks would keep all
	/// of the client's memory and request places between them. It is to start nothing more by
	/// itself meanwhile (see [`TransferNet::is_paused`](super::TransferNet::is_paused)).
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn draining(fut: F, signal: Option<watch::Receiver<bool>>) -> Self {
		Self {
			drains: true,
			..Self::new(fut, signal)
		}
	}
}

impl<F: Future> Future for Pausable<F> {
	type Output = F::Output;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let mut this = self.project();
		while let Some(signal) = this.signal.as_mut().as_pin_mut()
			&& let Poll::Ready(change) = signal.poll_next(cx)
		{
			if change.is_none() {
				// the signal closed: nothing would resume the future, so it counts as unpaused
				this.signal.set(None);
			}
		}
		// Asked of the signal, as the stream gives a change only once its wake has come, and
		// something else may have woken the future before. Its value is under a lock the page, which
		// may not wait for one, takes to pause and resume: unchanged, the lock is not taken.
		let changed = match &mut this.clock.signal {
			Some(signal) if this.signal.is_some() => {
				let changed = signal.has_changed().unwrap_or(false);
				changed.then(|| *signal.borrow_and_update())
			}
			_ => Some(false),
		};
		if let Some(paused) = changed {
			this.clock.set(paused);
		}
		if this.clock.is_paused() && !(*this.drains && *this.started) {
			return Poll::Pending;
		}
		*this.started = true;
		let fut = this.fut;
		polled_with_pause(this.clock, || fut.poll(cx))
	}
}
