//! The SDK's clock and timers.
//!
//! Natively these are tokio's, re-exported unchanged but for [`interval`], which, like the web's,
//! does not fire missed ticks back to back. On the web they replace wasmtimer, which
//! keeps one timer heap that every wasm thread shares, driven by a `setTimeout` chain on whichever
//! thread last woke it and advanced with that thread's clock. A deadline there is late for as long
//! as that thread is busy (the cache worker in a synchronous apply) or parked in `Atomics.wait` (a
//! rayon thread), and off by the gap between the two threads' time origins. The web timers here
//! are one `setTimeout` on the event loop of the thread that waits on them, which nothing but that
//! thread being busy delays, and the web [`Instant`] is the time since the Unix epoch, on which
//! two threads' readings agree up to the difference between the `timeOrigin` snapshots their
//! contexts took, near zero unless the OS slept or the wall clock stepped between their creation.
//!
//! On the web a timer is bound to the thread that first polls it (`futures_timer::Delay` is a
//! `SendWrapper`): poll and drop it on that thread, as a task's own locals are.

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod wasm;

mod loop_timer;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::time::Duration;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use tokio::time::{Instant, Sleep, sleep, sleep_until, timeout};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use tokio::time::{Interval, MissedTickBehavior};
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) use wasm::{Instant, Sleep, sleep, sleep_until, timeout};

pub(crate) use loop_timer::LoopTimer;

// The socket's ping timer: the service-worker build has no socket.
#[cfg(all(target_family = "wasm", target_os = "unknown", feature = "wasm-full"))]
pub(crate) use wasm::interval;

/// Ticks every `period`, the first tick at once. A tick that comes late moves the ones after it:
/// the next is due a `period` after the late one ([`MissedTickBehavior::Delay`]), where tokio's
/// default would fire the missed ticks back to back, a burst of pings for the socket.
///
/// The web's does not burst either, but keeps to the original schedule after a tick late by less
/// than a `period` and moves it only after a longer delay: with a 10 s period and a tick 3 s late,
/// the next one is due 10 s later here and 7 s later on the web.
///
/// # Panics
///
/// On a zero `period`, as tokio's `interval`.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn interval(period: Duration) -> Interval {
	let mut interval = tokio::time::interval(period);
	interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
	interval
}

#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod tests {
	use std::time::Duration;

	use super::{Instant, interval, sleep};

	#[tokio::test(start_paused = true)]
	async fn an_interval_delays_the_tick_after_a_missed_one_instead_of_bursting() {
		let period = Duration::from_secs(10);
		let mut interval = interval(period);
		let first = interval.tick().await;
		// Past the ticks due at 10, 20 and 30 s.
		sleep(period * 3 + period / 2).await;
		let resumed = Instant::now();
		// The first of them is ready at once...
		assert_eq!(interval.tick().await, first + period);
		assert_eq!(Instant::now(), resumed);
		// ...and the next is a period after that, not the other two back to back.
		assert_eq!(interval.tick().await, resumed + period);
		assert_eq!(Instant::now(), resumed + period);
	}
}
