//! The web timers: tokio's surface, on `setTimeout` of the calling thread.

use std::{
	pin::Pin,
	task::{Context, Poll, ready},
	time::Duration,
};

use futures_timer::Delay;

pub(crate) use wasmtimer::std::Instant;

/// The longest delay `setTimeout` takes, 2^31 - 1 ms. A longer one fires at once.
const MAX_TIMEOUT: Duration = Duration::from_millis(2_147_483_647);

/// Added to a delay before `Delay` truncates it to the whole milliseconds `setTimeout` takes, so
/// that it is rounded up instead: a timeout a fraction short of its deadline would only set
/// another for the rest.
const ROUND_UP: Duration = Duration::from_nanos(999_999);

/// Waits until a deadline, as tokio's `Sleep`: polled again once it has elapsed, it is ready
/// again.
pub(crate) struct Sleep {
	deadline: Instant,
	// Set on the first poll, so the timeout belongs to the thread that waits on it, and a sleep
	// that is never polled (a disabled `select!` branch's) sets none.
	delay: Option<Delay>,
}

pub(crate) fn sleep(duration: Duration) -> Sleep {
	sleep_until(Instant::now() + duration)
}

pub(crate) fn sleep_until(deadline: Instant) -> Sleep {
	Sleep {
		deadline,
		delay: None,
	}
}

impl Sleep {
	/// Waits until `deadline` instead, whether the old one has elapsed or not.
	pub(crate) fn reset(self: Pin<&mut Self>, deadline: Instant) {
		let this = self.get_mut();
		// A later deadline keeps the timeout already set, and `poll` sets another for the rest
		// once it fires: the socket pushes its liveness deadline back on every frame it receives.
		if deadline < this.deadline {
			this.delay = None;
		}
		this.deadline = deadline;
	}
}

impl Future for Sleep {
	type Output = ();

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
		let this = self.get_mut();
		loop {
			if let Some(delay) = &mut this.delay {
				ready!(Pin::new(delay).poll(cx));
				this.delay = None;
			}
			// A timeout fires before the deadline when the deadline was pushed back after it was
			// set, or when it was capped at `MAX_TIMEOUT`.
			let remaining = this.deadline.saturating_duration_since(Instant::now());
			if remaining.is_zero() {
				return Poll::Ready(());
			}
			this.delay = Some(Delay::new(remaining.min(MAX_TIMEOUT) + ROUND_UP));
		}
	}
}

/// A [`timeout`] whose future had not finished by its deadline.
#[derive(Debug)]
pub(crate) struct Elapsed;

/// Runs `future` until it finishes or `duration` has passed, as tokio's `timeout`: a future that
/// is ready when the deadline is due wins.
pub(crate) fn timeout<F: Future>(
	duration: Duration,
	future: F,
) -> impl Future<Output = Result<F::Output, Elapsed>> {
	let deadline = sleep(duration);
	async move {
		tokio::select! {
			biased;
			output = future => Ok(output),
			() = deadline => Err(Elapsed),
		}
	}
}

/// Ticks every `period`, the first tick at once, as tokio's `Interval`, except that a late tick
/// is not made up for (see [`Interval::tick`]).
pub(crate) struct Interval {
	period: Duration,
	next: Sleep,
}

/// # Panics
///
/// On a zero `period`, as tokio's `interval`.
pub(crate) fn interval(period: Duration) -> Interval {
	assert!(period > Duration::ZERO, "`period` must be non-zero.");
	Interval {
		period,
		next: sleep(Duration::ZERO),
	}
}

impl Interval {
	/// Waits for the next tick and returns when it was due. The tick after it is due a `period`
	/// later, or a `period` after now when that has passed already: the ticks a busy thread
	/// missed are skipped, where tokio's default would run them back to back, a burst of pings
	/// for the socket.
	pub(crate) async fn tick(&mut self) -> Instant {
		(&mut self.next).await;
		let due = self.next.deadline;
		let now = Instant::now();
		let next = due + self.period;
		Pin::new(&mut self.next).reset(if next > now { next } else { now + self.period });
		due
	}
}

// Runs under `wasm-bindgen-test` on wasm32 (e.g. `wasm-pack test --node`), on the real
// `setTimeout`, so the waits are real ones, kept to tens of milliseconds.
#[cfg(test)]
mod tests {
	use std::{future::pending, pin::pin, time::Duration};

	use wasm_bindgen_test::wasm_bindgen_test;

	use super::{Instant, interval, sleep, sleep_until, timeout};

	/// How late a timer may end and still pass: `setTimeout` runs no earlier than asked, and later
	/// by however long the event loop takes to get to it.
	const SLACK: Duration = Duration::from_millis(40);

	/// Blocks the thread for `duration`, as a synchronous task does: no timer's callback runs
	/// meanwhile.
	fn block_for(duration: Duration) {
		let end = Instant::now() + duration;
		while Instant::now() < end {}
	}

	fn assert_took(begin: Instant, duration: Duration) {
		let elapsed = begin.elapsed();
		assert!(
			elapsed >= duration && elapsed < duration + SLACK,
			"took {elapsed:?}, expected {duration:?}"
		);
	}

	#[wasm_bindgen_test]
	async fn a_sleep_ends_once_its_duration_has_passed() {
		let begin = Instant::now();
		sleep(Duration::from_millis(50)).await;
		assert_took(begin, Duration::from_millis(50));
	}

	#[wasm_bindgen_test]
	async fn a_sleep_until_a_deadline_that_has_passed_is_ready_on_its_first_poll() {
		let mut sleep = sleep_until(Instant::now());
		assert!(futures::poll!(&mut sleep).is_ready());
	}

	#[wasm_bindgen_test]
	async fn a_sleep_reset_to_an_earlier_deadline_ends_at_it() {
		let begin = Instant::now();
		let mut sleep = pin!(sleep(Duration::from_secs(10)));
		assert!(futures::poll!(sleep.as_mut()).is_pending());
		sleep.as_mut().reset(begin + Duration::from_millis(30));
		sleep.await;
		assert_took(begin, Duration::from_millis(30));
	}

	#[wasm_bindgen_test]
	async fn a_sleep_reset_to_a_later_deadline_waits_for_it() {
		let begin = Instant::now();
		let mut sleep = pin!(sleep(Duration::from_millis(30)));
		assert!(futures::poll!(sleep.as_mut()).is_pending());
		sleep.as_mut().reset(begin + Duration::from_millis(80));
		sleep.await;
		assert_took(begin, Duration::from_millis(80));
	}

	#[wasm_bindgen_test]
	async fn a_sleep_that_has_ended_is_ready_again() {
		let mut sleep = sleep(Duration::from_millis(10));
		(&mut sleep).await;
		assert!(futures::poll!(&mut sleep).is_ready());
	}

	#[wasm_bindgen_test]
	async fn timeout_returns_the_output_of_a_future_that_finishes_in_time() {
		let output = timeout(Duration::from_millis(50), async {
			sleep(Duration::from_millis(10)).await;
			7
		})
		.await;
		assert!(matches!(output, Ok(7)));
	}

	#[wasm_bindgen_test]
	async fn timeout_elapses_on_a_future_that_does_not_finish() {
		let begin = Instant::now();
		let output = timeout(Duration::from_millis(30), pending::<()>()).await;
		assert!(output.is_err());
		assert_took(begin, Duration::from_millis(30));
	}

	#[wasm_bindgen_test]
	async fn an_interval_ticks_at_once_then_every_period() {
		let period = Duration::from_millis(30);
		let begin = Instant::now();
		let mut interval = interval(period);
		let first = interval.tick().await;
		assert!(begin.elapsed() < SLACK);
		for n in 1..=3 {
			let due = interval.tick().await;
			assert_eq!(due, first + period * n);
			assert!(Instant::now().saturating_duration_since(due) < SLACK);
		}
	}

	#[wasm_bindgen_test]
	async fn an_interval_skips_the_ticks_a_blocked_thread_missed() {
		let period = Duration::from_millis(20);
		let mut interval = interval(period);
		let first = interval.tick().await;
		// Past the ticks due at 20, 40 and 60 ms.
		block_for(period * 3 + period / 2);
		let resumed = Instant::now();
		// The first of them is ready as soon as the thread is free...
		assert_eq!(interval.tick().await, first + period);
		assert!(resumed.elapsed() < SLACK);
		// ...and the next is a period after that, not the other two back to back.
		let next = interval.tick().await;
		assert!(next >= resumed + period);
		assert_took(resumed, period);
	}
}
