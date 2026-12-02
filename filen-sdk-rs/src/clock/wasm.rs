//! The web clock and timers: tokio's surface, on the time since the Unix epoch, which threads of
//! the page read alike up to the gap between their `timeOrigin` snapshots (see [`Instant`]), and
//! on `setTimeout` of the calling thread.

use std::{
	ops::{Add, AddAssign, Sub, SubAssign},
	pin::Pin,
	task::{Context, Poll, Waker},
	time::Duration,
};

use futures_timer::Delay;
use wasm_bindgen::{JsValue, prelude::wasm_bindgen};
use web_sys::js_sys::{Reflect, global};

#[wasm_bindgen]
extern "C" {
	type Performance;

	#[wasm_bindgen(thread_local_v2, js_name = performance)]
	static PERFORMANCE: Performance;

	#[wasm_bindgen(method, getter = timeOrigin)]
	fn time_origin(this: &Performance) -> f64;

	#[wasm_bindgen(method)]
	fn now(this: &Performance) -> f64;
}

thread_local! {
	/// Where this thread's `performance.now()` counts from, in ms since the Unix epoch. A worker
	/// the SDK spawns counts from the page's origin, which its bootstrap
	/// (`filen-sdk-worker-thread.js`) rebases `performance.now()` onto and leaves in
	/// `__filenMainTimeOrigin`; any other thread (the page, a rayon worker, the service worker)
	/// counts from its own `performance.timeOrigin`, its creation.
	static ORIGIN: f64 = Reflect::get(&global(), &JsValue::from_str("__filenMainTimeOrigin"))
		.ok()
		.and_then(|origin| origin.as_f64())
		.unwrap_or_else(|| PERFORMANCE.with(Performance::time_origin));
}

/// A measurement of a monotonic clock, as tokio's `Instant`: the time since the Unix epoch, as the
/// calling thread's `timeOrigin` snapshot plus its `performance.now()`.
///
/// `performance.now()` alone counts from the calling thread's origin, which differs between
/// threads the SDK did not spawn, so a reading taken on one and compared on another would be off
/// by the gap between their origins. Adding the origin makes a deadline or a lease age agree
/// across threads up to the difference between the contexts' `timeOrigin` snapshots: each is the
/// wall clock when its context was created, and `performance.now()` runs on a monotonic clock
/// from there, so the two differ only by however far the wall clock moved against the monotonic
/// one between their creation, near zero unless the OS slept or the wall clock stepped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Instant(Duration);

impl Instant {
	pub(crate) fn now() -> Self {
		let millis = ORIGIN.with(|origin| *origin) + PERFORMANCE.with(Performance::now);
		// Finite and positive: a time on a clock that started before the page.
		Self(Duration::try_from_secs_f64(millis / 1000.0).unwrap_or_default())
	}

	pub(crate) fn duration_since(&self, earlier: Self) -> Duration {
		self.saturating_duration_since(earlier)
	}

	pub(crate) fn saturating_duration_since(&self, earlier: Self) -> Duration {
		self.0.saturating_sub(earlier.0)
	}

	pub(crate) fn elapsed(&self) -> Duration {
		Self::now().saturating_duration_since(*self)
	}

	pub(crate) fn checked_add(&self, duration: Duration) -> Option<Self> {
		self.0.checked_add(duration).map(Self)
	}

	pub(crate) fn checked_sub(&self, duration: Duration) -> Option<Self> {
		self.0.checked_sub(duration).map(Self)
	}
}

impl Add<Duration> for Instant {
	type Output = Self;

	/// # Panics
	///
	/// On overflow, as std's and tokio's.
	fn add(self, duration: Duration) -> Self {
		self.checked_add(duration)
			.expect("overflow when adding duration to instant")
	}
}

impl AddAssign<Duration> for Instant {
	fn add_assign(&mut self, duration: Duration) {
		*self = *self + duration;
	}
}

impl Sub<Duration> for Instant {
	type Output = Self;

	/// # Panics
	///
	/// On underflow, as std's and tokio's.
	fn sub(self, duration: Duration) -> Self {
		self.checked_sub(duration)
			.expect("overflow when subtracting duration from instant")
	}
}

impl SubAssign<Duration> for Instant {
	fn sub_assign(&mut self, duration: Duration) {
		*self = *self - duration;
	}
}

impl Sub for Instant {
	type Output = Duration;

	/// Saturating, as std's and tokio's.
	fn sub(self, earlier: Self) -> Duration {
		self.saturating_duration_since(earlier)
	}
}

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
	// The waker of the last poll that returned `Pending`, which `reset` wakes when it drops the
	// timeout for an earlier deadline. Dropping the timeout wakes the task as well, but only as a
	// side effect of how gloo-timers builds it: the timeout's callback owns the sender of the
	// channel its future waits on, and dropping a sender wakes the receiver's task.
	waker: Option<Waker>,
}

pub(crate) fn sleep(duration: Duration) -> Sleep {
	sleep_until(Instant::now() + duration)
}

pub(crate) fn sleep_until(deadline: Instant) -> Sleep {
	Sleep {
		deadline,
		delay: None,
		waker: None,
	}
}

impl Sleep {
	/// When it is due, as tokio's `deadline`.
	pub(crate) fn deadline(&self) -> Instant {
		self.deadline
	}

	/// Waits until `deadline` instead, whether the old one has elapsed or not. A task waiting on
	/// the sleep is woken when the deadline moves earlier, so that it waits for the new one, as
	/// with tokio's `reset`.
	pub(crate) fn reset(self: Pin<&mut Self>, deadline: Instant) {
		let this = self.get_mut();
		// A later deadline keeps the timeout already set, and `poll` sets another for the rest
		// once it fires: the socket pushes its liveness deadline back on every frame it receives,
		// and a fetch its body's on every read.
		if deadline < this.deadline
			&& this.delay.take().is_some()
			&& let Some(waker) = this.waker.take()
		{
			// The task polls again and sets a timeout for the new deadline.
			waker.wake();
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
				if Pin::new(delay).poll(cx).is_pending() {
					match &mut this.waker {
						Some(waker) if waker.will_wake(cx.waker()) => {}
						waker => *waker = Some(cx.waker().clone()),
					}
					return Poll::Pending;
				}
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

/// A [`timeout`] whose future had not finished by its deadline. Displayed as tokio's.
#[derive(Debug, thiserror::Error)]
#[error("deadline has elapsed")]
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

#[cfg(feature = "wasm-full")]
/// Ticks every `period`, the first tick at once, as tokio's `Interval`, except that missed ticks
/// do not come back to back (see [`Interval::tick`]).
pub(crate) struct Interval {
	period: Duration,
	next: Sleep,
}

/// # Panics
///
/// On a zero `period`, as tokio's `interval`.
#[cfg(feature = "wasm-full")]
pub(crate) fn interval(period: Duration) -> Interval {
	assert!(period > Duration::ZERO, "`period` must be non-zero.");
	Interval {
		period,
		next: sleep(Duration::ZERO),
	}
}

#[cfg(feature = "wasm-full")]
impl Interval {
	/// Waits for the next tick and returns when it was due. The tick after it is due a `period`
	/// later, or a `period` after now when that has passed already. A tick late by less than a
	/// `period` keeps the original schedule, and only a longer delay moves the ticks after it,
	/// where tokio's `MissedTickBehavior::Delay` moves them after any late tick and tokio's default
	/// would run the missed ticks back to back, a burst of pings for the socket.
	pub(crate) async fn tick(&mut self) -> Instant {
		(&mut self.next).await;
		let due = self.next.deadline;
		let now = Instant::now();
		let next = due + self.period;
		Pin::new(&mut self.next).reset(if next > now { next } else { now + self.period });
		due
	}
}

// Runs under `wasm-bindgen-test` on wasm32, on the real `setTimeout`, so the waits are real ones,
// kept to tens of milliseconds. The crate's other unit tests do not build for wasm32, so the
// `web_clock_tests` target compiles this file on its own (see there for the command). A timer
// fires no earlier than asked, and later by however long the event loop takes to get to it, so
// the tests bound a wait from below only: a loaded runner must not fail correct code.
#[cfg(all(test, feature = "wasm-full"))]
mod tests {
	use std::{
		cell::RefCell,
		future::{pending, poll_fn},
		pin::{Pin, pin},
		rc::Rc,
		task::Poll,
		time::Duration,
	};

	use futures::channel::oneshot;
	use wasm_bindgen_futures::spawn_local;
	use wasm_bindgen_test::wasm_bindgen_test;
	use web_sys::js_sys::Date;

	use super::{Elapsed, Instant, interval, sleep, sleep_until, timeout};

	/// Blocks the thread for `duration`, as a synchronous task does: no timer's callback runs
	/// meanwhile.
	fn block_for(duration: Duration) {
		let end = Instant::now() + duration;
		while Instant::now() < end {}
	}

	fn assert_took_at_least(begin: Instant, duration: Duration) {
		let elapsed = begin.elapsed();
		assert!(
			elapsed >= duration,
			"took {elapsed:?}, expected at least {duration:?}"
		);
	}

	#[wasm_bindgen_test]
	fn an_instant_is_the_time_since_the_unix_epoch() {
		let wall = Duration::from_secs_f64(Date::now() / 1000.0);
		let instant = Instant::now().0;
		assert!(
			instant.abs_diff(wall) < Duration::from_secs(1),
			"{instant:?} against the wall clock's {wall:?}"
		);
	}

	#[wasm_bindgen_test]
	async fn a_sleep_ends_once_its_duration_has_passed() {
		let begin = Instant::now();
		sleep(Duration::from_millis(50)).await;
		assert_took_at_least(begin, Duration::from_millis(50));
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
		// Under the 10 s the timeout set by the first poll would take.
		timeout(Duration::from_secs(5), sleep)
			.await
			.expect("the sleep waited for its old deadline");
		assert_took_at_least(begin, Duration::from_millis(30));
	}

	#[wasm_bindgen_test]
	async fn a_task_waiting_on_a_sleep_reset_to_an_earlier_deadline_wakes_at_it() {
		let begin = Instant::now();
		let shared = Rc::new(RefCell::new(sleep(Duration::from_secs(10))));
		let (done, finished) = oneshot::channel();
		spawn_local({
			let shared = Rc::clone(&shared);
			async move {
				poll_fn(|cx| Pin::new(&mut *shared.borrow_mut()).poll(cx)).await;
				// The receiver is gone only once the test has failed.
				let _ = done.send(());
			}
		});
		// The other task has polled the sleep and waits on its 10 s timeout by now.
		sleep(Duration::from_millis(20)).await;
		Pin::new(&mut *shared.borrow_mut()).reset(begin + Duration::from_millis(50));
		// Under the 10 s the timeout set by the other task's first poll would take.
		timeout(Duration::from_secs(5), finished)
			.await
			.expect("the task slept until the old deadline")
			.expect("the task waiting on the sleep was dropped");
		assert_took_at_least(begin, Duration::from_millis(50));
	}

	#[wasm_bindgen_test]
	fn a_sleep_reports_the_deadline_it_was_last_reset_to() {
		let begin = Instant::now();
		let mut sleep = pin!(sleep_until(begin + Duration::from_secs(10)));
		assert_eq!(sleep.deadline(), begin + Duration::from_secs(10));
		sleep.as_mut().reset(begin + Duration::from_secs(20));
		assert_eq!(sleep.deadline(), begin + Duration::from_secs(20));
		sleep.as_mut().reset(begin + Duration::from_secs(5));
		assert_eq!(sleep.deadline(), begin + Duration::from_secs(5));
	}

	#[wasm_bindgen_test]
	async fn a_sleep_reset_to_a_later_deadline_waits_for_it() {
		let begin = Instant::now();
		let mut sleep = pin!(sleep(Duration::from_millis(30)));
		assert!(futures::poll!(sleep.as_mut()).is_pending());
		sleep.as_mut().reset(begin + Duration::from_millis(80));
		sleep.await;
		assert_took_at_least(begin, Duration::from_millis(80));
	}

	#[wasm_bindgen_test]
	async fn a_sleep_that_has_ended_is_ready_again() {
		let mut sleep = sleep(Duration::from_millis(10));
		(&mut sleep).await;
		assert!(futures::poll!(&mut sleep).is_ready());
	}

	#[wasm_bindgen_test]
	async fn timeout_returns_the_output_of_a_future_that_finishes_in_time() {
		let output = timeout(Duration::from_secs(10), async {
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
		assert_took_at_least(begin, Duration::from_millis(30));
	}

	#[wasm_bindgen_test]
	fn an_elapsed_timeout_displays_as_tokios() {
		assert_eq!(Elapsed.to_string(), "deadline has elapsed");
	}

	#[wasm_bindgen_test]
	async fn an_interval_ticks_at_once_then_every_period() {
		let period = Duration::from_millis(30);
		let mut interval = interval(period);
		let Poll::Ready(mut previous) = futures::poll!(pin!(interval.tick())) else {
			panic!("the first tick was not ready at once");
		};
		for _ in 0..3 {
			let due = interval.tick().await;
			// On the grid, or a period after a late tick.
			assert!(
				due >= previous + period,
				"a tick due at {due:?}, under a period after {previous:?}"
			);
			assert!(Instant::now() >= due, "a tick due at {due:?} came early");
			previous = due;
		}
	}

	#[wasm_bindgen_test]
	async fn an_interval_delays_the_tick_after_those_a_blocked_thread_missed() {
		let period = Duration::from_millis(20);
		let mut interval = interval(period);
		let first = interval.tick().await;
		// Past the ticks due at 20, 40 and 60 ms.
		block_for(period * 3 + period / 2);
		let resumed = Instant::now();
		// The first of them is the one that comes when the thread is free, at once: due a period
		// after the first tick, or later if that one came late, but before the thread was free...
		let missed = interval.tick().await;
		assert!(
			missed >= first + period && missed <= resumed,
			"the missed tick was due at {missed:?}, after a first at {first:?}"
		);
		// ...and the next is a period after that, not the other two back to back.
		let next = interval.tick().await;
		assert!(
			next >= resumed + period,
			"the tick after a missed one was due at {next:?}"
		);
		assert_took_at_least(resumed, period);
	}
}
