//! [`LoopTimer`], in a file of its own so that the `web_clock_tests` target can build it with the
//! web clock: it reaches the clock through `crate::clock`, which is the web clock module there.

use std::{future::pending, pin::Pin, time::Duration};

use crate::clock::{Instant, Sleep, sleep_until};

/// The one [`Sleep`] a loop waits on turn after turn, made on the first wait and reset only when
/// the deadline moves. A `sleep` built in every turn of a `select!` loop sets a timer each time it
/// is polled, on the web a `setTimeout` and a `clearTimeout` per turn; a reset to a later
/// deadline keeps the timer already set (see [`Sleep::reset`] on the web).
///
/// Between waits the sleep stays set for its last deadline, so the task may be woken once for a
/// deadline nobody waits on any more, and polls again to no effect.
#[derive(Default)]
pub(crate) struct LoopTimer(Option<Pin<Box<Sleep>>>);

impl LoopTimer {
	/// Waits until `deadline`, or forever without one. Ready at once for a deadline that has
	/// passed, as `sleep_until`.
	pub(crate) async fn until(&mut self, deadline: Option<Instant>) {
		let Some(deadline) = deadline else {
			return pending().await;
		};
		let sleep = match &mut self.0 {
			Some(sleep) => {
				if sleep.deadline() != deadline {
					sleep.as_mut().reset(deadline);
				}
				sleep
			}
			None => self.0.insert(Box::pin(sleep_until(deadline))),
		};
		sleep.as_mut().await;
	}

	/// Waits `duration` from the first poll, as `sleep(duration)` built in its place.
	pub(crate) async fn after(&mut self, duration: Duration) {
		self.until(Some(Instant::now() + duration)).await;
	}
}

#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod tests {
	use std::{
		pin::pin,
		task::{Context, Waker},
		time::Duration,
	};

	use super::LoopTimer;
	use crate::clock::{Instant, sleep};

	/// Whether `future` is ready on one poll.
	fn ready_now(future: impl Future<Output = ()>) -> bool {
		pin!(future)
			.poll(&mut Context::from_waker(Waker::noop()))
			.is_ready()
	}

	#[tokio::test(start_paused = true)]
	async fn a_loop_timer_ends_at_its_deadline() {
		let begin = Instant::now();
		let mut timer = LoopTimer::default();
		timer.until(Some(begin + Duration::from_secs(5))).await;
		assert_eq!(Instant::now(), begin + Duration::from_secs(5));
	}

	#[tokio::test(start_paused = true)]
	async fn a_loop_timer_without_a_deadline_never_ends() {
		let mut timer = LoopTimer::default();
		let waited = tokio::time::timeout(Duration::from_secs(3600), timer.until(None)).await;
		assert!(waited.is_err());
	}

	#[tokio::test(start_paused = true)]
	async fn a_loop_timer_waits_for_the_deadline_it_is_given_next() {
		let begin = Instant::now();
		let mut timer = LoopTimer::default();
		// A wait dropped before its deadline, as a `select!` arm another arm beat.
		assert!(!ready_now(
			timer.until(Some(begin + Duration::from_secs(10)))
		));
		timer.until(Some(begin + Duration::from_secs(3))).await;
		assert_eq!(Instant::now(), begin + Duration::from_secs(3));
		timer.until(Some(begin + Duration::from_secs(8))).await;
		assert_eq!(Instant::now(), begin + Duration::from_secs(8));
	}

	#[tokio::test(start_paused = true)]
	async fn a_loop_timer_is_ready_again_for_a_deadline_that_has_passed() {
		let begin = Instant::now();
		let mut timer = LoopTimer::default();
		timer.until(Some(begin + Duration::from_secs(2))).await;
		assert!(ready_now(timer.until(Some(begin + Duration::from_secs(2)))));
		assert!(ready_now(timer.until(Some(begin + Duration::from_secs(1)))));
	}

	#[tokio::test(start_paused = true)]
	async fn a_loop_timer_after_a_duration_counts_from_each_wait() {
		let begin = Instant::now();
		let mut timer = LoopTimer::default();
		assert!(!ready_now(timer.after(Duration::from_secs(4))));
		sleep(Duration::from_secs(3)).await;
		timer.after(Duration::from_secs(4)).await;
		assert_eq!(Instant::now(), begin + Duration::from_secs(7));
	}
}

// Runs under `wasm-bindgen-test` in the `web_clock_tests` target, on the real `setTimeout`, as the
// web clock's own tests do (see `clock/wasm.rs`): the waits are real, kept to tens of
// milliseconds, and bounded from below only.
#[cfg(all(
	test,
	target_family = "wasm",
	target_os = "unknown",
	feature = "wasm-full"
))]
mod web_tests {
	use std::{pin::pin, time::Duration};

	use wasm_bindgen::JsValue;
	use wasm_bindgen_test::wasm_bindgen_test;
	use web_sys::js_sys::Function;

	use super::LoopTimer;
	use crate::clock::{Instant, timeout};

	/// Counts the calls to the global `setTimeout`, which the timers' glue looks up on every call,
	/// from its creation until [`SetTimeoutCount::stop`].
	struct SetTimeoutCount(Function);

	impl SetTimeoutCount {
		fn start() -> Self {
			let start = Function::new_no_args(
				"const original = globalThis.setTimeout;
				let calls = 0;
				globalThis.setTimeout = (...args) => {
					calls += 1;
					return original(...args);
				};
				return () => {
					globalThis.setTimeout = original;
					return calls;
				};",
			);
			Self(
				start
					.call0(&JsValue::UNDEFINED)
					.expect("wrapping setTimeout threw")
					.into(),
			)
		}

		/// Puts the global `setTimeout` back and returns how often it was called.
		fn stop(self) -> f64 {
			self.0
				.call0(&JsValue::UNDEFINED)
				.expect("restoring setTimeout threw")
				.as_f64()
				.expect("the count is a number")
		}
	}

	fn assert_took_at_least(begin: Instant, duration: Duration) {
		let elapsed = begin.elapsed();
		assert!(
			elapsed >= duration,
			"took {elapsed:?}, expected at least {duration:?}"
		);
	}

	#[wasm_bindgen_test]
	async fn a_loop_timer_given_later_deadlines_keeps_its_timer_and_ends_at_the_last() {
		let begin = Instant::now();
		let mut timer = LoopTimer::default();
		let count = SetTimeoutCount::start();
		// Waits dropped before their deadline, as `select!` arms another arm beat, each pushing
		// the deadline back, as a loop does on every turn something else happened.
		for millis in [30, 45, 60, 75] {
			let wait = pin!(timer.until(Some(begin + Duration::from_millis(millis))));
			assert!(futures::poll!(wait).is_pending());
		}
		timer.until(Some(begin + Duration::from_millis(90))).await;
		// One timeout for the first deadline, kept through every later one, and one for the rest
		// once it fired: not one per wait, which would be five. The count is one when the first
		// timeout fires so late that the last deadline has passed already, and three when the
		// second fires a fraction of a millisecond before it (node runs timers on a loop clock
		// truncated to whole milliseconds), leaving a remainder that takes one more.
		let count = count.stop();
		assert!(
			(1.0..=3.0).contains(&count),
			"setTimeout was called {count} times"
		);
		assert_took_at_least(begin, Duration::from_millis(90));
	}

	#[wasm_bindgen_test]
	async fn a_loop_timer_given_an_earlier_deadline_ends_at_it() {
		let begin = Instant::now();
		let mut timer = LoopTimer::default();
		{
			let wait = pin!(timer.until(Some(begin + Duration::from_secs(10))));
			assert!(futures::poll!(wait).is_pending());
		}
		// Under the 10 s the timeout set for the first deadline would take.
		timeout(
			Duration::from_secs(5),
			timer.until(Some(begin + Duration::from_millis(30))),
		)
		.await
		.expect("the loop timer waited for its old deadline");
		assert_took_at_least(begin, Duration::from_millis(30));
	}
}
