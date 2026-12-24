//! The files-at-once limit: how many file transfers move at once, the rest waiting their turn in
//! the order they started.

use std::{
	collections::{BTreeMap, BTreeSet},
	num::NonZeroUsize,
	sync::{
		Arc, Mutex, MutexGuard, PoisonError, Weak,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	task::{Context, Poll, Waker},
};

use tokio::sync::watch;

use super::Wakers;
use crate::network::TransferNet;

/// The client's file slots. A file transfer takes one before it holds any memory, the oldest
/// waiting first, and gives it back once it has nothing left to send or fetch (see
/// [`FileSlot`]). Only files take slots: a directory, a zip or a drive job is made of what it
/// moves, and an interactive read never waits for one.
pub(crate) struct FileSlots {
	state: Mutex<SlotsState>,
	next_id: AtomicU64,
}

/// A slot's place in line: its transfer's, then its own.
type SlotKey = (u64, u64);

struct SlotsState {
	/// `None` for no limit.
	cap: Option<NonZeroUsize>,
	/// Slots in use, paused ones not counted.
	running: usize,
	tickets: BTreeMap<SlotKey, Ticket>,
	/// The tickets waiting for a slot, unpaused.
	queue: BTreeSet<SlotKey>,
	/// The paused tickets of files that moved, each with the signal that pauses it, if known: a
	/// receiver that has seen the pause, so that only what came after counts as a change.
	aside: BTreeMap<SlotKey, Option<watch::Receiver<bool>>>,
}

enum Ticket {
	Queued(Option<Waker>),
	Running,
	/// Its host paused it: it holds no slot meanwhile.
	Paused(Option<Waker>),
}

impl SlotsState {
	/// Whether a waiting file may move. A paused one its signal has resumed counts as moving: it
	/// takes its slot back once it is polled, which the waiting files of the same directory may
	/// be before it.
	fn has_room(&self) -> bool {
		self.cap.is_none_or(|cap| {
			// Its value is under a lock the page, which may not wait for one, takes to pause and
			// resume: unchanged, the signal pauses the file still, and the lock is not taken.
			let resumed = |signal: &&watch::Receiver<bool>| {
				signal.has_changed().unwrap_or(true) && !*signal.borrow()
			};
			let resumed = self.aside.values().flatten().filter(resumed).count();
			self.running + resumed < cap.get()
		})
	}

	/// Hands the free slots to the oldest waiting.
	fn serve(&mut self, wakers: &mut Wakers) {
		while self.has_room() {
			let Some(key) = self.queue.pop_first() else {
				return;
			};
			if let Some(ticket) = self.tickets.get_mut(&key)
				&& let Ticket::Queued(waker) = std::mem::replace(ticket, Ticket::Running)
			{
				self.running += 1;
				if let Some(waker) = waker {
					wakers.push(waker);
				}
			}
		}
	}
}

impl FileSlots {
	pub(crate) fn new(cap: Option<NonZeroUsize>) -> Self {
		Self {
			state: Mutex::new(SlotsState {
				cap,
				running: 0,
				tickets: BTreeMap::new(),
				queue: BTreeSet::new(),
				aside: BTreeMap::new(),
			}),
			next_id: AtomicU64::new(0),
		}
	}

	fn lock(&self) -> MutexGuard<'_, SlotsState> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// How many files move at once, `None` for no limit.
	pub(crate) fn cap(&self) -> Option<NonZeroUsize> {
		self.lock().cap
	}

	/// Sets the limit from now on. Raised, the files waiting start at once; lowered, the files
	/// moving finish and none starts until fewer than the new limit move.
	pub(crate) fn set_cap(&self, cap: Option<NonZeroUsize>) {
		let mut wakers = Wakers::default();
		{
			let mut state = self.lock();
			state.cap = cap;
			state.serve(&mut wakers);
		}
		wakers.wake();
	}

	/// A slot for a file of the transfer `seq`, taken when it is first waited for.
	pub(crate) fn slot(self: &Arc<Self>, seq: u64) -> FileSlot {
		FileSlot(Arc::new(SlotInner {
			slots: Arc::clone(self),
			key: (seq, self.next_id.fetch_add(1, Ordering::Relaxed)),
			admitted: AtomicBool::new(false),
		}))
	}

	#[cfg(test)]
	pub(crate) fn running(&self) -> usize {
		self.lock().running
	}

	#[cfg(test)]
	pub(crate) fn queued(&self) -> usize {
		self.lock().queue.len()
	}
}

/// A file transfer's slot: given back when the last handle is dropped, which a transfer does once
/// it has nothing left to send or fetch, fails or is dropped. Cloned handles share it.
#[derive(Clone)]
pub(crate) struct FileSlot(Arc<SlotInner>);

pub(crate) struct SlotInner {
	slots: Arc<FileSlots>,
	key: SlotKey,
	/// Set once it got its slot: a slot once got is never taken back, only set aside while its
	/// host pauses it.
	admitted: AtomicBool,
}

impl FileSlot {
	/// Waits for the slot: at once while fewer files than the limit move and none older waits.
	/// The wait joins the host's pause (see [`crate::network::PauseClock`]): paused, it waits out
	/// of line, and a slot it got is set aside until the host resumes it.
	/// A wait counts as a wait of `net` for its turn (see [`TransferNet::wait_turn`]).
	pub(crate) async fn admitted(&self, net: &TransferNet) {
		net.wait_turn(std::future::poll_fn(|cx| self.poll_admitted(cx)))
			.await;
	}

	/// Whether it has its slot, without waiting for it.
	pub(crate) fn is_admitted(&self) -> bool {
		self.0.admitted.load(Ordering::Acquire)
	}

	/// Takes the slot if it can be had now, without joining the line when it cannot.
	pub(crate) fn try_admit(&self) -> bool {
		if self.is_admitted() {
			return true;
		}
		let inner = &self.0;
		let mut state = inner.slots.lock();
		let admitted = !state.tickets.contains_key(&inner.key)
			&& state.queue.first().is_none_or(|first| *first > inner.key)
			&& state.has_room();
		if admitted {
			crate::network::join_host_pause(SlotHandle(Arc::downgrade(inner)));
			state.running += 1;
			state.tickets.insert(inner.key, Ticket::Running);
			drop(state);
			inner.admitted.store(true, Ordering::Release);
		}
		admitted
	}

	fn poll_admitted(&self, cx: &mut Context<'_>) -> Poll<()> {
		if self.is_admitted() {
			return Poll::Ready(());
		}
		let inner = &self.0;
		let mut state = inner.slots.lock();
		let running = match state.tickets.get_mut(&inner.key) {
			None => {
				crate::network::join_host_pause(SlotHandle(Arc::downgrade(inner)));
				let first = state.queue.first().is_none_or(|first| *first > inner.key);
				if first && state.has_room() {
					state.running += 1;
					state.tickets.insert(inner.key, Ticket::Running);
					true
				} else {
					state
						.tickets
						.insert(inner.key, Ticket::Queued(Some(cx.waker().clone())));
					state.queue.insert(inner.key);
					false
				}
			}
			Some(Ticket::Running) => true,
			Some(Ticket::Queued(waker) | Ticket::Paused(waker)) => {
				match waker {
					Some(waker) => waker.clone_from(cx.waker()),
					None => *waker = Some(cx.waker().clone()),
				}
				false
			}
		};
		drop(state);
		if running {
			inner.admitted.store(true, Ordering::Release);
			Poll::Ready(())
		} else {
			Poll::Pending
		}
	}
}

impl Drop for SlotInner {
	fn drop(&mut self) {
		let mut wakers = Wakers::default();
		{
			let mut state = self.slots.lock();
			match state.tickets.remove(&self.key) {
				Some(Ticket::Running) => state.running -= 1,
				Some(Ticket::Queued(_)) => {
					state.queue.remove(&self.key);
				}
				Some(Ticket::Paused(_)) => {
					state.aside.remove(&self.key);
				}
				None => {}
			}
			state.serve(&mut wakers);
		}
		wakers.wake();
	}
}

/// A slot as its host's pause sees it: it lives no longer than its transfer.
#[derive(Debug)]
pub(crate) struct SlotHandle(Weak<SlotInner>);

impl SlotHandle {
	/// Whether its transfer still holds the slot.
	pub(crate) fn is_live(&self) -> bool {
		self.0.strong_count() > 0
	}

	/// Its host paused its transfer, by `signal` if it is known, or resumed it. Paused, it holds no
	/// slot: one it had goes to the oldest waiting, and a wait for one leaves the line. Resumed, a
	/// transfer that moved in its slot moves on at once, past the limit if others took its place
	/// meanwhile, as it may hold memory they wait for; one that waited, or had not moved in the slot
	/// it was handed, takes its old place in line again. Said again, it only hands on what is free
	/// (see [`SlotsState::has_room`]).
	pub(crate) fn set_paused(&self, paused: bool, signal: Option<&watch::Receiver<bool>>) {
		let Some(inner) = self.0.upgrade() else {
			return;
		};
		let mut wakers = Wakers::default();
		{
			let mut state = inner.slots.lock();
			let SlotsState {
				tickets,
				queue,
				running,
				aside,
				..
			} = &mut *state;
			let Some(ticket) = tickets.get_mut(&inner.key) else {
				return;
			};
			*ticket = match (paused, std::mem::replace(ticket, Ticket::Running)) {
				(true, Ticket::Running) => {
					*running -= 1;
					if inner.admitted.load(Ordering::Acquire) {
						aside.insert(inner.key, signal.cloned());
					}
					Ticket::Paused(None)
				}
				(true, Ticket::Queued(waker)) => {
					queue.remove(&inner.key);
					Ticket::Paused(waker)
				}
				(true, Ticket::Paused(waker)) => {
					// resumed and paused again before it was polled
					if let Some(seen) = aside.get_mut(&inner.key) {
						*seen = signal.cloned();
					}
					Ticket::Paused(waker)
				}
				(false, Ticket::Paused(waker)) => {
					if aside.remove(&inner.key).is_some() {
						*running += 1;
						Ticket::Running
					} else {
						queue.insert(inner.key);
						Ticket::Queued(waker)
					}
				}
				(_, unchanged) => unchanged,
			};
			state.serve(&mut wakers);
		}
		wakers.wake();
	}
}
