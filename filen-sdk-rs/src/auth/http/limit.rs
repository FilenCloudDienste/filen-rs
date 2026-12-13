use std::{
	num::NonZeroU32,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	task::Poll,
	time::Duration,
};

use futures::{FutureExt, future::BoxFuture};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use governor::InsufficientCapacity;
use tokio::sync::RwLock;
use tower::{Layer, Service};

use crate::clock::{Instant, sleep_until};

/// One rate, as the generic cell rate algorithm (GCRA) with the semantics of governor's
/// `Quota::per_second`: a cell every `interval`, at most `burst` cells at once.
///
/// Every acquire reserves its own admission instant from the shared theoretical arrival time
/// (`tat`) and sleeps once, on its own timer, until then. Nothing it waits on depends on another
/// waiter being polled, and no waiter wakes another: one waiting on its timer while another
/// thread is busy, or while a paused transfer holds an earlier reservation unpolled, is admitted
/// on time. Admissions are served in reservation order, whatever their amount, so a large
/// amount reserved first goes ahead of small ones reserved after it.
///
/// The reservation is a compare-exchange loop on one atomic, which never blocks: on the web it
/// can run on the page's main thread, where a blocking wait is not allowed. Times are nanoseconds
/// since `origin`, on [`crate::clock`], so the reservations and the timers that wait them out read
/// the same clock: tokio's natively (paused in tests), and on the web the time since the Unix
/// epoch, on which threads agree up to the gap between their `timeOrigin` snapshots (see
/// [`crate::clock`]).
struct Limiter {
	origin: Instant,
	/// The time one cell takes to replenish, in nanoseconds: a second divided by the rate, as
	/// governor's `Quota::per_second` divides it.
	interval: u64,
	/// The most cells one acquire can take, and the most the limiter banks while idle.
	burst: NonZeroU32,
	/// The theoretical arrival time, in nanoseconds since `origin`: when the limiter would be
	/// empty again had no time passed. Each reservation moves it on by `interval` per cell.
	tat: AtomicU64,
}

impl Limiter {
	fn new(per_second: NonZeroU32) -> Self {
		let interval = Duration::from_secs(1) / per_second.get();
		let interval = u64::try_from(interval.as_nanos())
			.unwrap_or(u64::MAX)
			.max(1);
		Self {
			origin: Instant::now(),
			interval,
			burst: per_second,
			// Start drained, as though a full burst was taken at `origin`, so a limiter cannot admit
			// a full burst on top of the traffic already sent this second.
			tat: AtomicU64::new(interval.saturating_mul(u64::from(per_second.get()))),
		}
	}

	/// A limiter of `per_second` taking over from `old`, which only paced waits took from: what
	/// `old` is owed past being empty is owed to it too, at its rate.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	fn following(old: &Self, per_second: NonZeroU32) -> Self {
		let new = Self::new(per_second);
		let empty_at = old
			.tat
			.load(Ordering::Relaxed)
			.saturating_sub(old.now())
			.saturating_sub(old.interval.saturating_mul(u64::from(old.burst.get())));
		let owed = (empty_at / old.interval).saturating_mul(new.interval);
		new.tat.fetch_add(owed, Ordering::Relaxed);
		new
	}

	fn now(&self) -> u64 {
		u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
	}

	/// Reserves `cells` (at most `burst`) at the earliest instant the limiter admits them after
	/// the reservations already made.
	fn reserve(&self, cells: NonZeroU32) -> Reservation<'_> {
		let now = self.now();
		let weight = self.interval.saturating_mul(u64::from(cells.get()));
		// How far the arrival time may run ahead of the admission: the cells the limiter holds
		// besides these.
		let tolerance = self
			.interval
			.saturating_mul(u64::from(self.burst.get().saturating_sub(cells.get())));
		// Only this atomic is shared, so its own modification order is all the ordering needed.
		let mut tat = self.tat.load(Ordering::Relaxed);
		loop {
			let admission = now.max(tat.saturating_sub(tolerance));
			let next = tat.max(now).saturating_add(weight);
			match self
				.tat
				.compare_exchange_weak(tat, next, Ordering::Relaxed, Ordering::Relaxed)
			{
				Ok(_) => {
					return Reservation {
						limiter: Some(self),
						before: tat,
						after: next,
						admission: (admission > now).then_some(admission),
					};
				}
				Err(current) => tat = current,
			}
		}
	}

	/// Takes `cells`, as many as they are, if the limiter has room for a burst now; else, taking
	/// nothing, when it will have, in nanoseconds since `origin`. A body taken whole may leave the
	/// arrival time far ahead (a mebibyte at 1 KB/s, about 17 minutes); the bank stays a second's.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	fn take_when_room(&self, cells: NonZeroU32) -> Option<u64> {
		let now = self.now();
		let weight = self.interval.saturating_mul(u64::from(cells.get()));
		let bank = self.interval.saturating_mul(u64::from(self.burst.get()));
		let mut tat = self.tat.load(Ordering::Relaxed);
		loop {
			let room_at = tat.saturating_sub(bank);
			if room_at > now {
				return Some(room_at);
			}
			let next = tat.max(now).saturating_add(weight);
			match self
				.tat
				.compare_exchange_weak(tat, next, Ordering::Relaxed, Ordering::Relaxed)
			{
				Ok(_) => return None,
				Err(current) => tat = current,
			}
		}
	}

	/// Gives `cells` taken for a body that turned out smaller, or went unused, back: the arrival
	/// time is moved back by them, atomically. Below now that changes nothing, as the next take
	/// starts from now (`tat.max(now)`), so a limiter with nothing owed and its bank full is left
	/// as it is; one still within its bank, a fresh one started drained among them (see
	/// [`Limiter::new`]), gains that much room, at most a burst. Waits already asleep are not
	/// woken, and go at their own instant.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	fn give_back(&self, cells: u32) {
		let weight = self.interval.saturating_mul(u64::from(cells));
		let _ = self
			.tat
			.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |tat| {
				Some(tat.saturating_sub(weight))
			});
	}

	/// Waits until the limiter admits `cells` (at most `burst`).
	///
	/// Cancellation safe: dropping the future gives the reservation back if no later one was made
	/// since. Otherwise its cells stay reserved and go unused, rather than move every later
	/// reservation, whose waiter may already be asleep until its own instant.
	async fn wait_turn(&self, cells: NonZeroU32) {
		let reservation = self.reserve(cells);
		// Each reservation moves the arrival time on by at most about a second (`burst` cells of
		// `interval`), so the instant is centuries short of overflowing the clock.
		if let Some(admission) = reservation
			.admission
			.and_then(|admission| self.origin.checked_add(Duration::from_nanos(admission)))
		{
			sleep_until(admission).await;
		}
		reservation.admit();
	}
}

/// Cells reserved on a [`Limiter`], given back on drop unless admitted.
struct Reservation<'a> {
	/// The limiter to give the cells back to, until they are admitted.
	limiter: Option<&'a Limiter>,
	/// The arrival time before the reservation and after it.
	before: u64,
	after: u64,
	/// When the cells are admitted, in nanoseconds since the limiter's origin, if not at once.
	admission: Option<u64>,
}

impl Reservation<'_> {
	fn admit(mut self) {
		self.limiter = None;
	}
}

impl Drop for Reservation<'_> {
	fn drop(&mut self) {
		if let Some(limiter) = self.limiter {
			// Only while this is the latest reservation: the arrival time only grows but for these
			// give-backs, which each restore the value before their own reservation, so it equals
			// `after` only while this reservation is the latest one standing. A failure leaves the
			// cells reserved and unused.
			let _ = limiter.tat.compare_exchange(
				self.after,
				self.before,
				Ordering::Relaxed,
				Ordering::Relaxed,
			);
		}
	}
}

/// Kilobytes a [`RateLimiter::pace`] took ahead for a body, which its
/// [`RateLimiter::settle`] counts.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
pub(crate) type Paid = u32;

/// `bytes` as the kilobytes a paced limiter counts, rounded up; `None` for none.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
fn kilobytes(bytes: u64) -> Option<NonZeroU32> {
	NonZeroU32::new(u32::try_from(bytes.div_ceil(1024)).unwrap_or(u32::MAX))
}

#[derive(Clone)]
pub struct RateLimiter {
	limiter: Arc<RwLock<Option<Arc<Limiter>>>>,
	/// Woken when the rate changes, so a paced wait measured on the old rate takes the new one.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	changed: Arc<tokio::sync::Notify>,
}

impl Default for RateLimiter {
	fn default() -> Self {
		Self::with(None)
	}
}

impl RateLimiter {
	pub(crate) fn new(per_second: NonZeroU32) -> Self {
		Self::with(Some(Arc::new(Limiter::new(per_second))))
	}

	fn with(limiter: Option<Arc<Limiter>>) -> Self {
		Self {
			limiter: Arc::new(RwLock::new(limiter)),
			#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
			changed: Arc::default(),
		}
	}

	pub(crate) async fn acquire(&self) {
		// Clone the Arc'd limiter and drop the read guard before awaiting, so a concurrent set_*
		// (which queues a writer on the fair RwLock) is not blocked behind in-flight acquires that
		// are still waiting out the old rate.
		let limiter = self.limiter.read().await.clone();
		if let Some(limiter) = limiter {
			limiter.wait_turn(NonZeroU32::MIN).await;
		}
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) async fn acquire_amount(
		&self,
		amount: NonZeroU32,
	) -> Result<(), InsufficientCapacity> {
		let limiter = self.limiter.read().await.clone();
		if let Some(limiter) = limiter {
			// An amount the limiter can never hold fails at once, as governor's `check_n` refuses
			// it, and reserves nothing.
			if amount > limiter.burst {
				return Err(InsufficientCapacity(limiter.burst.get()));
			}
			limiter.wait_turn(amount).await;
		}
		Ok(())
	}

	/// Whether no rate is set, as far as can be told without waiting: a body that goes whole then
	/// needs no wait at all.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) fn is_unlimited(&self) -> bool {
		self.limiter
			.try_read()
			.is_ok_and(|limiter| limiter.is_none())
	}

	/// Waits until the limiter lets `bytes` through, counted in kilobytes (1024 bytes) and as many
	/// as they are: for a body that goes out, or comes in, whole. The bytes are taken only once the
	/// limiter has room for a burst, more than a burst included, which leaves it owing the rest:
	/// the rate holds on average, a wait that is dropped took nothing, and one under way follows a
	/// change of the rate at once. What was taken, 0 without a limit.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) async fn pace(&self, bytes: u64) -> Paid {
		let Some(kilobytes) = kilobytes(bytes) else {
			return 0;
		};
		loop {
			let changed = self.changed.notified();
			let mut changed = std::pin::pin!(changed);
			changed.as_mut().enable();
			let Some(limiter) = self.limiter.read().await.clone() else {
				return 0;
			};
			let Some(due) = limiter.take_when_room(kilobytes) else {
				return kilobytes.get();
			};
			let Some(due) = limiter.origin.checked_add(Duration::from_nanos(due)) else {
				return 0;
			};
			tokio::select! {
				() = sleep_until(due) => {}
				() = changed => {}
			}
		}
	}

	/// Settles a body of `bytes` with what was `paid` for it ahead (see [`pace`](Self::pace)), on
	/// the limiter in force: a shortfall is paced, a surplus given back (see [`Limiter::give_back`]).
	/// A limiter that took over in between carried what was paid over as owed (see
	/// [`change_paced_rate_per_sec`]), so the body is charged once. One set afresh after the limit
	/// was lifted carries nothing over and starts drained: a surplus given back to it frees that
	/// much room, at most a burst.
	///
	/// [`change_paced_rate_per_sec`]: Self::change_paced_rate_per_sec
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) async fn settle(&self, paid: Paid, bytes: u64) {
		let owed = kilobytes(bytes).map_or(0, NonZeroU32::get);
		if owed == paid {
			return;
		}
		if let Some(shortfall) = NonZeroU32::new(owed.saturating_sub(paid)) {
			self.pace(u64::from(shortfall.get()) * 1024).await;
		} else {
			self.give_back(paid - owed);
		}
	}

	/// Gives `kilobytes` paid ahead for a body that goes unused back to the limiter in force, as
	/// [`settle`](Self::settle) gives back a surplus; skipped while the rate is being changed.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) fn give_back(&self, kilobytes: Paid) {
		if kilobytes > 0
			&& let Ok(limiter) = self.limiter.try_read()
			&& let Some(limiter) = limiter.as_ref()
		{
			limiter.give_back(kilobytes);
		}
	}

	/// Replaces the rate. Requests already waiting finish on the old rate and its reservations,
	/// which they pay; requests from here on reserve on the new one.
	pub(crate) async fn change_rate_per_sec(&self, per_second: Option<NonZeroU32>) {
		let mut lock = self.limiter.write().await;
		*lock = per_second.map(|per_second| Arc::new(Limiter::new(per_second)));
		drop(lock);
		#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
		self.changed.notify_waiters();
	}

	/// [`change_rate_per_sec`](Self::change_rate_per_sec) for a limiter only [`pace`](Self::pace)
	/// waits on, which takes bytes as they go and leaves no reservation behind: what the old rate
	/// is still owed is carried over, at the new rate, so a change lets no bytes through unpaid,
	/// and waits under way move to the new rate at once.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) async fn change_paced_rate_per_sec(&self, per_second: Option<NonZeroU32>) {
		let mut lock = self.limiter.write().await;
		*lock = per_second.map(|per_second| {
			Arc::new(match lock.as_deref() {
				Some(old) => Limiter::following(old, per_second),
				None => Limiter::new(per_second),
			})
		});
		drop(lock);
		self.changed.notify_waiters();
	}
}

enum RateLimiterServiceState {
	Reset,
	InnerPollSuceeded,
	AwaitingPermit(BoxFuture<'static, ()>),
	AllocatedPermit,
}

impl PartialEq for RateLimiterServiceState {
	fn eq(&self, other: &Self) -> bool {
		matches!(
			(self, other),
			(
				RateLimiterServiceState::Reset,
				RateLimiterServiceState::Reset
			) | (
				RateLimiterServiceState::InnerPollSuceeded,
				RateLimiterServiceState::InnerPollSuceeded,
			) | (
				RateLimiterServiceState::AllocatedPermit,
				RateLimiterServiceState::AllocatedPermit,
			) | (
				RateLimiterServiceState::AwaitingPermit { .. },
				RateLimiterServiceState::AwaitingPermit { .. },
			)
		)
	}
}

pub(crate) struct GlobalRateLimiterService<S> {
	inner: S,
	limiter: RateLimiter,
	state: RateLimiterServiceState,
}

impl<S: Clone> Clone for GlobalRateLimiterService<S> {
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			limiter: self.limiter.clone(),
			state: RateLimiterServiceState::Reset,
		}
	}
}

#[derive(Clone)]
pub(crate) struct GlobalRateLimitLayer {
	pub(crate) limiter: RateLimiter,
}

impl GlobalRateLimitLayer {
	pub fn new(per_second: NonZeroU32) -> Self {
		Self {
			limiter: RateLimiter::new(per_second),
		}
	}
}

impl<S> Layer<S> for GlobalRateLimitLayer {
	type Service = GlobalRateLimiterService<S>;

	fn layer(&self, service: S) -> Self::Service {
		GlobalRateLimiterService {
			inner: service,
			limiter: self.limiter.clone(),
			state: RateLimiterServiceState::Reset,
		}
	}
}

impl<S, Req> Service<Req> for GlobalRateLimiterService<S>
where
	S: Service<Req>,
{
	type Response = S::Response;
	type Error = S::Error;
	type Future = S::Future;

	fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> Poll<Result<(), Self::Error>> {
		if self.state == RateLimiterServiceState::AllocatedPermit {
			return Poll::Ready(Ok(()));
		}

		if self.state == RateLimiterServiceState::Reset {
			match self.inner.poll_ready(cx) {
				Poll::Ready(Ok(())) => {
					self.state = RateLimiterServiceState::InnerPollSuceeded;
				}
				other => return other,
			}
		}

		if let RateLimiterServiceState::AwaitingPermit(fut) = &mut self.state {
			fut.poll_unpin(cx).map(|()| Ok(()))
		} else {
			let limiter = self.limiter.clone();
			let mut fut = Box::pin(async move {
				limiter.acquire().await;
			});
			match fut.poll_unpin(cx) {
				Poll::Ready(()) => {
					self.state = RateLimiterServiceState::AllocatedPermit;
					Poll::Ready(Ok(()))
				}
				Poll::Pending => {
					self.state = RateLimiterServiceState::AwaitingPermit(fut);
					Poll::Pending
				}
			}
		}
	}

	fn call(&mut self, req: Req) -> Self::Future {
		self.state = RateLimiterServiceState::Reset;
		self.inner.call(req)
	}
}

#[cfg(test)]
mod tests {
	use std::{
		num::NonZeroU32,
		pin::Pin,
		sync::{
			Arc,
			atomic::{AtomicUsize, Ordering},
		},
		task::{Context, Poll},
		time::{Duration, Instant},
	};

	use futures::{FutureExt, future::join_all, poll};

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	use governor::InsufficientCapacity;

	use super::RateLimiter;
	use crate::clock;

	type Waiter = Pin<Box<dyn Future<Output = clock::Instant> + Send>>;

	/// `count` acquires on `limiter`, each resolving to when it was admitted, polled once in order
	/// so they reserve their cells in that order.
	async fn queued_waiters(limiter: &RateLimiter, count: usize) -> Vec<Waiter> {
		let mut waiters = Vec::with_capacity(count);
		for _ in 0..count {
			let limiter = limiter.clone();
			let mut waiter: Waiter = Box::pin(async move {
				limiter.acquire().await;
				clock::Instant::now()
			});
			assert!(poll!(waiter.as_mut()).is_pending());
			waiters.push(waiter);
		}
		waiters
	}

	#[tokio::test(start_paused = true)]
	async fn waiters_at_saturation_are_admitted_at_the_rate_in_arrival_order() {
		let start = clock::Instant::now();
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let waiters = queued_waiters(&limiter, 5).await;

		// Polled last to first, so a waiter that took whichever cell it found free would go first.
		let mut admitted = join_all(waiters.into_iter().rev()).await;
		admitted.reverse();

		let step = Duration::from_millis(100);
		assert_eq!(admitted, [1, 2, 3, 4, 5].map(|n| start + step * n).to_vec());
	}

	/// Counts the polls of a waiter.
	struct Counted {
		waiter: Waiter,
		polls: Arc<AtomicUsize>,
	}

	impl Future for Counted {
		type Output = clock::Instant;

		fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<clock::Instant> {
			self.polls.fetch_add(1, Ordering::Relaxed);
			self.waiter.as_mut().poll(cx)
		}
	}

	#[tokio::test(start_paused = true)]
	async fn a_waiter_wakes_only_for_its_own_turn() {
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let waiters = queued_waiters(&limiter, 5).await;

		let mut tasks = Vec::with_capacity(waiters.len());
		let mut polls = Vec::with_capacity(waiters.len());
		for waiter in waiters {
			let count = Arc::new(AtomicUsize::new(0));
			tasks.push(tokio::spawn(Counted {
				waiter,
				polls: Arc::clone(&count),
			}));
			polls.push(count);
		}
		for task in tasks {
			task.await.unwrap();
		}

		// At most the first poll on spawning and one when the waiter's own timer fires. A waiter
		// that slept until every cell, to find another waiter had taken it, would be polled once
		// per cell before its own.
		let polls: Vec<_> = polls
			.iter()
			.map(|count| count.load(Ordering::Relaxed))
			.collect();
		assert!(polls.iter().all(|&count| count <= 2), "polls: {polls:?}");
	}

	#[tokio::test(start_paused = true)]
	async fn an_unpolled_first_waiter_does_not_hold_back_a_later_one() {
		let start = clock::Instant::now();
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		// Polled once, then never again, as a paused transfer's request.
		let _unpolled = queued_waiters(&limiter, 1).await;

		let admitted = clock::timeout(Duration::from_secs(1), async {
			limiter.acquire().await;
			clock::Instant::now()
		})
		.await;

		assert_eq!(admitted, Ok(start + Duration::from_millis(200)));
	}

	#[tokio::test(start_paused = true)]
	async fn an_unpolled_waiter_in_between_does_not_hold_back_later_ones() {
		let start = clock::Instant::now();
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let mut waiters = queued_waiters(&limiter, 3).await;

		let _unpolled = waiters.remove(1);
		let admitted = clock::timeout(Duration::from_secs(1), join_all(waiters)).await;

		let step = Duration::from_millis(100);
		assert_eq!(admitted, Ok(vec![start + step, start + step * 3]));
	}

	#[tokio::test(start_paused = true)]
	async fn dropping_the_first_waiter_does_not_stall_the_others() {
		let start = clock::Instant::now();
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let mut waiters = queued_waiters(&limiter, 3).await;

		// Halfway through the first waiter's wait.
		clock::sleep(Duration::from_millis(50)).await;
		drop(waiters.remove(0));
		let admitted = join_all(waiters).await;

		// The others keep their own instants; the dropped cell goes unused, as later reservations
		// were made after it.
		let step = Duration::from_millis(100);
		assert_eq!(admitted, [start + step * 2, start + step * 3]);
	}

	#[tokio::test(start_paused = true)]
	async fn dropping_a_waiter_in_between_does_not_stall_the_others() {
		let start = clock::Instant::now();
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let mut waiters = queued_waiters(&limiter, 3).await;

		drop(waiters.remove(1));
		let admitted = join_all(waiters).await;

		let step = Duration::from_millis(100);
		assert_eq!(admitted, [start + step, start + step * 3]);
	}

	#[tokio::test(start_paused = true)]
	async fn dropping_the_latest_waiter_gives_its_cell_back() {
		let start = clock::Instant::now();
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let mut waiters = queued_waiters(&limiter, 3).await;

		drop(waiters.pop());
		waiters.extend(queued_waiters(&limiter, 1).await);
		let admitted = join_all(waiters).await;

		let step = Duration::from_millis(100);
		assert_eq!(admitted, [start + step, start + step * 2, start + step * 3]);
	}

	#[tokio::test(start_paused = true)]
	async fn waiters_past_the_burst_are_admitted_at_the_rate() {
		let start = clock::Instant::now();
		let limiter = RateLimiter::new(NonZeroU32::new(64).unwrap());
		let waiters = queued_waiters(&limiter, 128).await;

		let admitted = join_all(waiters).await;

		// Tokio's timers fire on whole milliseconds, so each waiter wakes up to a millisecond after
		// its instant.
		let step = Duration::from_micros(15_625);
		for (n, admitted) in (1..=128).zip(admitted) {
			let due = start + step * n;
			assert!(
				(due..due + Duration::from_millis(1)).contains(&admitted),
				"waiter {n} admitted {:?} after the start, due {:?}",
				admitted - start,
				due - start,
			);
		}
	}

	#[tokio::test(start_paused = true)]
	async fn a_new_limiter_starts_empty_and_banks_one_burst_while_idle() {
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let first = queued_waiters(&limiter, 1).await;
		let start = clock::Instant::now();
		assert_eq!(join_all(first).await, [start + Duration::from_millis(100)]);

		// Idle for well over a second banks the burst, and no more.
		clock::sleep(Duration::from_secs(5)).await;
		let idle_end = clock::Instant::now();
		for _ in 0..10 {
			assert_eq!(limiter.acquire().now_or_never(), Some(()));
		}
		let eleventh = queued_waiters(&limiter, 1).await;

		assert_eq!(
			join_all(eleventh).await,
			[idle_end + Duration::from_millis(100)]
		);
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test(start_paused = true)]
	async fn an_amount_over_the_burst_fails_without_waiting_behind_the_queue() {
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let _head = queued_waiters(&limiter, 1).await;

		let oversized = limiter.acquire_amount(NonZeroU32::new(11).unwrap());
		assert_eq!(
			poll!(Box::pin(oversized)),
			Poll::Ready(Err(InsufficientCapacity(10)))
		);
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test(start_paused = true)]
	async fn an_amount_of_the_burst_waits_its_turn() {
		let start = clock::Instant::now();
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		let head = queued_waiters(&limiter, 1).await;

		let whole_burst = limiter.acquire_amount(NonZeroU32::new(10).unwrap());
		let (head_admitted, whole_burst) = futures::join!(join_all(head), async {
			whole_burst.await.map(|()| clock::Instant::now())
		});

		let step = Duration::from_millis(100);
		assert_eq!(head_admitted, [start + step]);
		assert_eq!(whole_burst, Ok(start + step * 11));
	}

	/// Changing the rate must not be blocked by an in-flight `acquire` that is waiting out the old
	/// rate: the read guard has to be dropped before awaiting the limiter, or a `set_*` writer
	/// queued on the fair RwLock freezes every new request behind the existing waiters.
	#[tokio::test]
	async fn set_rate_is_not_blocked_by_in_flight_acquire() {
		// 1 req/s, with the initial burst drained by `new`, so the next acquire must wait ~1s.
		let limiter = RateLimiter::new(NonZeroU32::new(1).unwrap());
		let waiting = limiter.clone();
		let acquire = tokio::spawn(async move { waiting.acquire().await });
		// Let the spawned acquire take the read guard and start awaiting the limiter.
		tokio::time::sleep(Duration::from_millis(50)).await;

		let start = Instant::now();
		limiter
			.change_rate_per_sec(Some(NonZeroU32::new(1000).unwrap()))
			.await;
		let elapsed = start.elapsed();
		acquire.abort();

		assert!(
			elapsed < Duration::from_millis(500),
			"changing the rate blocked behind an in-flight acquire ({elapsed:?}); the read guard \
			 is held across the limiter await"
		);
	}

	/// A freshly installed limiter must start empty like `new` does, or the next instant admits a
	/// full extra burst on top of traffic already sent this second.
	#[tokio::test]
	async fn set_rate_drains_initial_burst() {
		let limiter = RateLimiter::default();
		limiter
			.change_rate_per_sec(Some(NonZeroU32::new(1).unwrap()))
			.await;

		// With the burst drained the first acquire must wait ~1s for a cell; without the drain the
		// fresh bucket admits immediately.
		let acquired_immediately =
			tokio::time::timeout(Duration::from_millis(100), limiter.acquire())
				.await
				.is_ok();
		assert!(
			!acquired_immediately,
			"the first acquire after set_rate returned immediately — the initial burst was not \
			 drained"
		);
	}

	/// Whole chunks, larger than the limiter's burst, each go at once and are paid for after: the
	/// next waits for the bytes before it, so the rate holds over chunks.
	#[tokio::test(start_paused = true)]
	async fn whole_chunks_larger_than_a_burst_are_paced_one_after_the_other() {
		let limiter = RateLimiter::new(NonZeroU32::new(100).unwrap());
		let mut admitted = Vec::new();
		for _ in 0..3 {
			limiter.pace(1024 * 1024).await;
			admitted.push(clock::Instant::now());
		}
		// a mebibyte is 1024 kilobytes, 10.24 s at 100 KB/s
		assert_eq!(admitted[1] - admitted[0], Duration::from_millis(10_240));
		assert_eq!(admitted[2] - admitted[1], Duration::from_millis(10_240));
	}

	/// A wait measured on a slow rate ends as soon as the rate is lifted, not at its old instant.
	#[tokio::test(start_paused = true)]
	async fn a_paced_wait_follows_a_change_of_the_rate_at_once() {
		let limiter = RateLimiter::new(NonZeroU32::new(1).unwrap());
		limiter.pace(1024 * 1024).await;
		let start = clock::Instant::now();
		let mut waiting = Box::pin(limiter.pace(1024 * 1024));
		assert!(poll!(waiting.as_mut()).is_pending());
		tokio::time::sleep(Duration::from_secs(1)).await;
		limiter.change_paced_rate_per_sec(None).await;
		waiting.await;
		assert_eq!(start.elapsed(), Duration::from_secs(1));
	}

	/// A change of the rate keeps what was owed, at the new rate: a chunk paced just before is
	/// still paid for, not forgiven.
	#[tokio::test(start_paused = true)]
	async fn a_change_of_the_rate_carries_over_what_is_owed() {
		let limiter = RateLimiter::new(NonZeroU32::new(100).unwrap());
		limiter.pace(1024 * 1024).await;
		let start = clock::Instant::now();
		limiter
			.change_paced_rate_per_sec(NonZeroU32::new(200))
			.await;
		limiter.pace(1024 * 1024).await;
		// 1024 kilobytes owed at 100 KB/s, owed at 200 KB/s: 5.12 s
		assert_eq!(start.elapsed(), Duration::from_millis(5_120));
	}

	/// A reservation limiter's change starts the new rate afresh: the waiters already reserved
	/// pay the old debt on the old limiter, and a request after the change does not pay it again.
	#[tokio::test(start_paused = true)]
	async fn a_change_of_a_reserving_rate_charges_nothing_twice() {
		let limiter = RateLimiter::new(NonZeroU32::new(10).unwrap());
		// Fewer than tokio's cooperative budget: past it, a waiter's one poll of the RwLock read
		// is answered Pending by the budget check after tokio's batch semaphore already took the
		// permit, which that never-polled-again waiter then never gives back.
		let queued = queued_waiters(&limiter, 40).await;
		let start = clock::Instant::now();
		limiter.change_rate_per_sec(NonZeroU32::new(20)).await;
		limiter.acquire().await;
		// the new rate starts empty: one cell of it, not the 4 s the queued 40 owe
		assert_eq!(start.elapsed(), Duration::from_millis(50));
		drop(queued);
	}

	/// A paced wait that is dropped took nothing: the next one goes when the bytes before it are
	/// through, not after the dropped one's too.
	#[tokio::test(start_paused = true)]
	async fn a_dropped_paced_wait_takes_nothing() {
		let limiter = RateLimiter::new(NonZeroU32::new(100).unwrap());
		limiter.pace(1024 * 1024).await;
		let start = clock::Instant::now();
		let mut dropped = Box::pin(limiter.pace(1024 * 1024));
		assert!(poll!(dropped.as_mut()).is_pending());
		drop(dropped);
		limiter.pace(1024 * 1024).await;
		assert_eq!(start.elapsed(), Duration::from_millis(10_240));
	}

	#[tokio::test(start_paused = true)]
	async fn pacing_without_a_limit_or_without_bytes_waits_for_nothing() {
		let start = clock::Instant::now();
		RateLimiter::default().pace(64 * 1024 * 1024).await;
		RateLimiter::new(NonZeroU32::new(16).unwrap()).pace(0).await;
		assert_eq!(start.elapsed(), Duration::ZERO);
	}
}
