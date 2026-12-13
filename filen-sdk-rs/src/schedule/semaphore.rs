//! A semaphore that serves its waiters by [`Priority`], resizable while its permits are held.

use std::{
	collections::{BTreeMap, BTreeSet, btree_map::Entry},
	ops::Deref,
	pin::Pin,
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	task::{Context, Poll, Waker},
};

use super::{Priority, Wakers};

/// Permits handed out by [`Priority`]: a waiter is served before every waiter behind it, and an
/// acquisition made now waits behind every waiter ahead of it. Within one priority, first come,
/// first served. A waiter that does not fit holds back those behind it, so a large one is never
/// starved by small ones.
///
/// With a share (the file-IO memory), a holder already holding some may take more only until it
/// holds half the size while another priority waits, and up to the size less the reserve while
/// none does: an oldest transfer that stalls holding what it took leaves the others room. Its
/// waiter is passed over meanwhile; one holding nothing may always take what fits.
///
/// Resizing never waits: grown, the waiters that now fit are served at once; shrunk, nobody is
/// served until less than the new size is held, so taking permits back ranks ahead of every
/// waiter.
pub(crate) struct PrioritySemaphore {
	state: Mutex<State>,
	/// What a lone holder leaves to others, `None` for no share.
	reserve: Option<usize>,
}

struct State {
	size: usize,
	held: usize,
	/// By priority, then by arrival.
	waiters: BTreeMap<(Priority, u64), Waiter>,
	/// Waiters served but not yet polled since.
	granted: BTreeSet<u64>,
	/// What each priority holds, kept only with a share.
	holders: BTreeMap<Priority, usize>,
	next_id: u64,
}

struct Waiter {
	n: usize,
	waker: Waker,
}

/// Whether `n` permits could go to a priority now.
enum Fit {
	Now,
	/// Only its share holds it back: a waiter behind it may go first.
	OverShare,
	NoRoom,
}

impl State {
	fn fit(&self, priority: Priority, n: usize, reserve: Option<usize>) -> Fit {
		if self.held.saturating_add(n) > self.size {
			return Fit::NoRoom;
		}
		if let Some(reserve) = reserve
			&& let Some(&holding) = self.holders.get(&priority)
		{
			// With others waiting a holder may cross half once, so two of them can each go past
			// it and leave no chunk idle; alone it never eats into the reserve.
			let over = if self.others_wait(priority) {
				holding >= self.size / 2
			} else {
				holding.saturating_add(n) > self.size.saturating_sub(reserve)
			};
			if over {
				return Fit::OverShare;
			}
		}
		Fit::Now
	}

	/// Whether a waiter of another priority than `priority` waits.
	fn others_wait(&self, priority: Priority) -> bool {
		let other = |((waiting, _), _): (&(Priority, u64), &Waiter)| *waiting != priority;
		self.waiters.first_key_value().is_some_and(other)
			|| self.waiters.last_key_value().is_some_and(other)
	}

	/// Whether an acquisition of `n` at `priority` made now goes ahead: every waiter ahead of it
	/// waits only for its share, and it fits.
	fn admits(&self, priority: Priority, n: usize, reserve: Option<usize>) -> bool {
		self.waiters
			.range(..=(priority, u64::MAX))
			.all(|(&(ahead, _), waiter)| {
				matches!(self.fit(ahead, waiter.n, reserve), Fit::OverShare)
			}) && matches!(self.fit(priority, n, reserve), Fit::Now)
	}

	fn take(&mut self, priority: Priority, n: usize, reserve: Option<usize>) {
		self.held += n;
		if reserve.is_some() {
			*self.holders.entry(priority).or_default() += n;
		}
	}

	fn give_back(&mut self, priority: Priority, n: usize, reserve: Option<usize>) {
		self.held -= n;
		if reserve.is_some()
			&& let Entry::Occupied(mut holding) = self.holders.entry(priority)
		{
			*holding.get_mut() -= n;
			if *holding.get() == 0 {
				holding.remove();
			}
		}
	}

	/// Serves the waiters in order while they fit, passing over those held back by their share.
	fn serve(&mut self, reserve: Option<usize>, wakers: &mut Wakers) {
		loop {
			let next = self.waiters.iter().find_map(|(&key, waiter)| {
				match self.fit(key.0, waiter.n, reserve) {
					Fit::Now => Some(Some(key)),
					Fit::OverShare => None,
					Fit::NoRoom => Some(None),
				}
			});
			let Some(Some(key)) = next else {
				return;
			};
			let Some(waiter) = self.waiters.remove(&key) else {
				return;
			};
			self.take(key.0, waiter.n, reserve);
			self.granted.insert(key.1);
			wakers.push(waiter.waker);
		}
	}
}

impl PrioritySemaphore {
	/// `size` permits, every holder free to take all of them.
	pub(crate) fn new(size: usize) -> Self {
		Self::build(size, None)
	}

	/// `size` permits, shared out as the type's doc says, `reserve` left to others by a lone
	/// holder.
	pub(crate) fn with_share(size: usize, reserve: usize) -> Self {
		Self::build(size, Some(reserve))
	}

	fn build(size: usize, reserve: Option<usize>) -> Self {
		Self {
			state: Mutex::new(State {
				size,
				held: 0,
				waiters: BTreeMap::new(),
				granted: BTreeSet::new(),
				holders: BTreeMap::new(),
				next_id: 0,
			}),
			reserve,
		}
	}

	fn lock(&self) -> MutexGuard<'_, State> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// How many permits it is sized to.
	pub(crate) fn size(&self) -> usize {
		self.lock().size
	}

	/// How many permits are free now: none while more than the size is held.
	#[cfg(test)]
	pub(crate) fn available_permits(&self) -> usize {
		let state = self.lock();
		state.size.saturating_sub(state.held)
	}

	/// Sizes it to `size` permits. Holders keep what they hold.
	pub(crate) fn resize(&self, size: usize) {
		let mut wakers = Wakers::default();
		{
			let mut state = self.lock();
			state.size = size;
			state.serve(self.reserve, &mut wakers);
		}
		wakers.wake();
	}

	/// Waits for `n` permits at `priority`.
	pub(crate) fn acquire(&self, n: usize, priority: Priority) -> Acquire<&Self> {
		Acquire::new(self, n, priority)
	}

	/// [`acquire`](Self::acquire), the permits holding the semaphore.
	pub(crate) fn acquire_owned(
		self: &Arc<Self>,
		n: usize,
		priority: Priority,
	) -> Acquire<Arc<Self>> {
		Acquire::new(Arc::clone(self), n, priority)
	}

	/// `n` permits at `priority` if an acquisition made now would get them at once.
	pub(crate) fn try_acquire(&self, n: usize, priority: Priority) -> Option<Permit<&Self>> {
		try_acquire_from(self, n, priority)
	}

	/// [`try_acquire`](Self::try_acquire), the permits holding the semaphore.
	#[cfg(any(feature = "archive", test))]
	pub(crate) fn try_acquire_owned(
		self: &Arc<Self>,
		n: usize,
		priority: Priority,
	) -> Option<Permit<Arc<Self>>> {
		try_acquire_from(Arc::clone(self), n, priority)
	}

	fn release(&self, priority: Priority, n: usize) {
		let mut wakers = Wakers::default();
		{
			let mut state = self.lock();
			state.give_back(priority, n, self.reserve);
			state.serve(self.reserve, &mut wakers);
		}
		wakers.wake();
	}
}

fn try_acquire_from<S>(semaphore: S, n: usize, priority: Priority) -> Option<Permit<S>>
where
	S: Deref<Target = PrioritySemaphore>,
{
	{
		let mut state = semaphore.lock();
		if !state.admits(priority, n, semaphore.reserve) {
			return None;
		}
		state.take(priority, n, semaphore.reserve);
	}
	Some(Permit {
		semaphore,
		priority,
		n,
	})
}

/// `n` permits of a [`PrioritySemaphore`], given back when dropped.
pub(crate) struct Permit<S: Deref<Target = PrioritySemaphore>> {
	semaphore: S,
	priority: Priority,
	n: usize,
}

impl<S: Deref<Target = PrioritySemaphore>> Permit<S> {
	pub(crate) fn num_permits(&self) -> usize {
		self.n
	}
}

impl<S: Deref<Target = PrioritySemaphore>> Drop for Permit<S> {
	fn drop(&mut self) {
		self.semaphore.release(self.priority, self.n);
	}
}

/// A wait for permits (see [`PrioritySemaphore::acquire`]). Dropped, it leaves the line, and
/// gives back permits it was served and not yet handed out.
pub(crate) struct Acquire<S: Deref<Target = PrioritySemaphore>> {
	/// `None` once the permits are handed out.
	semaphore: Option<S>,
	priority: Priority,
	n: usize,
	/// Its place in line, once it has one.
	queued: Option<u64>,
}

impl<S: Deref<Target = PrioritySemaphore>> Acquire<S> {
	fn new(semaphore: S, n: usize, priority: Priority) -> Self {
		Self {
			semaphore: Some(semaphore),
			priority,
			n,
			queued: None,
		}
	}

	fn handed_out(&mut self, semaphore: S) -> Poll<Permit<S>> {
		self.queued = None;
		Poll::Ready(Permit {
			semaphore,
			priority: self.priority,
			n: self.n,
		})
	}
}

impl<S: Deref<Target = PrioritySemaphore> + Unpin> Future for Acquire<S> {
	type Output = Permit<S>;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.get_mut();
		let semaphore = this
			.semaphore
			.take()
			.expect("an acquisition is not polled after it completed (should be impossible)");
		let ready = {
			let mut state = semaphore.lock();
			match this.queued {
				None if state.admits(this.priority, this.n, semaphore.reserve) => {
					state.take(this.priority, this.n, semaphore.reserve);
					true
				}
				None => {
					let id = state.next_id;
					state.next_id += 1;
					state.waiters.insert(
						(this.priority, id),
						Waiter {
							n: this.n,
							waker: cx.waker().clone(),
						},
					);
					this.queued = Some(id);
					false
				}
				Some(id) if state.granted.remove(&id) => true,
				Some(id) => {
					if let Some(waiter) = state.waiters.get_mut(&(this.priority, id)) {
						waiter.waker.clone_from(cx.waker());
					}
					false
				}
			}
		};
		if ready {
			this.handed_out(semaphore)
		} else {
			this.semaphore = Some(semaphore);
			Poll::Pending
		}
	}
}

impl<S: Deref<Target = PrioritySemaphore>> Drop for Acquire<S> {
	fn drop(&mut self) {
		let (Some(semaphore), Some(id)) = (&self.semaphore, self.queued) else {
			return;
		};
		let mut wakers = Wakers::default();
		{
			let mut state = semaphore.lock();
			if state.waiters.remove(&(self.priority, id)).is_none() && state.granted.remove(&id) {
				state.give_back(self.priority, self.n, semaphore.reserve);
			}
			// Leaving the line can let the ones behind through.
			state.serve(semaphore.reserve, &mut wakers);
		}
		wakers.wake();
	}
}

/// Permits of a [`PrioritySemaphore`] that hold it.
pub(crate) type OwnedPermit = Permit<Arc<PrioritySemaphore>>;

/// A semaphore as one transfer draws on it: at that transfer's priority, its permits holding the
/// semaphore. What a drive job takes the client's file-IO memory through, and a job's own floors.
#[derive(Clone)]
pub(crate) struct Budget {
	semaphore: Arc<PrioritySemaphore>,
	priority: Priority,
}

impl Budget {
	pub(crate) fn new(semaphore: Arc<PrioritySemaphore>, priority: Priority) -> Self {
		Self {
			semaphore,
			priority,
		}
	}

	/// A budget of `size` permits of its own, apart from every other.
	#[cfg(feature = "archive")]
	pub(crate) fn own(size: usize) -> Self {
		Self::new(Arc::new(PrioritySemaphore::new(size)), Priority::LAST)
	}

	pub(crate) fn acquire(&self, n: usize) -> Acquire<Arc<PrioritySemaphore>> {
		self.semaphore.acquire_owned(n, self.priority)
	}

	#[cfg(feature = "archive")]
	pub(crate) fn try_acquire(&self, n: usize) -> Option<OwnedPermit> {
		self.semaphore.try_acquire_owned(n, self.priority)
	}

	#[cfg(test)]
	pub(crate) fn available_permits(&self) -> usize {
		self.semaphore.available_permits()
	}
}
