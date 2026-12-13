use std::{
	num::NonZeroUsize,
	sync::Arc,
	task::{Context, Waker},
};

use super::{FileSlot, FileSlots, Lane, Priority, PrioritySemaphore};
use crate::network::{LONG_WAIT, PauseClock, TransferNet, polled_with_pause};

fn bulk(seq: u64) -> Priority {
	Lane::File.priority(seq)
}

fn cap(n: usize) -> Option<NonZeroUsize> {
	NonZeroUsize::new(n)
}

/// Whether `slot` has its slot after one wait for it, its wait counted as `net`'s.
fn admitted(slot: &FileSlot, net: &TransferNet) -> bool {
	let mut wait = Box::pin(slot.admitted(net));
	wait.as_mut()
		.poll(&mut Context::from_waker(Waker::noop()))
		.is_ready()
}

#[tokio::test]
async fn free_permits_go_to_the_waiters_by_priority_whatever_order_they_came_in() {
	let semaphore = PrioritySemaphore::new(1);
	let held = semaphore.try_acquire(1, bulk(0)).expect("free");
	let mut third = Box::pin(semaphore.acquire(1, bulk(3)));
	let mut first = Box::pin(semaphore.acquire(1, bulk(1)));
	let mut interactive = Box::pin(semaphore.acquire(1, Lane::Interactive.priority(9)));
	let mut second = Box::pin(semaphore.acquire(1, bulk(2)));
	for waiter in [&mut third, &mut first, &mut interactive, &mut second] {
		assert!(futures::poll!(waiter.as_mut()).is_pending());
	}

	drop(held);
	let held = interactive.await;
	assert!(futures::poll!(first.as_mut()).is_pending());
	drop(held);
	let held = first.await;
	drop(held);
	let held = second.await;
	assert!(futures::poll!(third.as_mut()).is_pending());
	drop(held);
	drop(third.await);
	assert_eq!(semaphore.available_permits(), 1);
}

#[tokio::test]
async fn a_permit_given_back_goes_straight_to_a_waiter_and_none_sits_idle() {
	let semaphore = PrioritySemaphore::new(2);
	let a = semaphore.try_acquire(1, bulk(0)).expect("free");
	let b = semaphore.try_acquire(1, bulk(1)).expect("free");
	let mut waiter = Box::pin(semaphore.acquire(1, bulk(2)));
	assert!(futures::poll!(waiter.as_mut()).is_pending());

	drop(a);
	assert_eq!(semaphore.available_permits(), 0);
	let c = waiter.await;
	drop((b, c));
	assert_eq!(semaphore.available_permits(), 2);
}

#[tokio::test]
async fn a_waiter_dropped_in_line_lets_the_ones_behind_it_through() {
	let semaphore = PrioritySemaphore::new(2);
	let held = semaphore.try_acquire(1, bulk(0)).expect("free");
	// needs two, so it holds back the one behind it
	let mut large = Box::pin(semaphore.acquire(2, bulk(1)));
	let mut small = Box::pin(semaphore.acquire(1, bulk(2)));
	assert!(futures::poll!(large.as_mut()).is_pending());
	assert!(futures::poll!(small.as_mut()).is_pending());

	drop(large);
	drop(small.await);
	drop(held);
	assert_eq!(semaphore.available_permits(), 2);
}

#[tokio::test]
async fn a_waiter_served_but_never_polled_hands_its_permits_on_when_dropped() {
	let semaphore = PrioritySemaphore::new(1);
	let held = semaphore.try_acquire(1, bulk(0)).expect("free");
	let mut unpolled = Box::pin(semaphore.acquire(1, bulk(1)));
	let mut next = Box::pin(semaphore.acquire(1, bulk(2)));
	assert!(futures::poll!(unpolled.as_mut()).is_pending());
	assert!(futures::poll!(next.as_mut()).is_pending());

	// served while nobody polls it
	drop(held);
	assert_eq!(semaphore.available_permits(), 0);
	assert!(futures::poll!(next.as_mut()).is_pending());

	drop(unpolled);
	drop(next.await);
	assert_eq!(semaphore.available_permits(), 1);
}

#[tokio::test]
async fn growing_serves_the_waiters_at_once_and_shrinking_serves_none_until_under() {
	let semaphore = PrioritySemaphore::new(2);
	let a = semaphore.try_acquire(1, bulk(0)).expect("free");
	let b = semaphore.try_acquire(1, bulk(1)).expect("free");
	let mut waiter = Box::pin(semaphore.acquire(1, bulk(2)));
	assert!(futures::poll!(waiter.as_mut()).is_pending());

	semaphore.resize(3);
	let c = waiter.await;
	assert_eq!(semaphore.size(), 3);

	// taking permits back ranks ahead of every waiter, an interactive one too
	semaphore.resize(1);
	let mut waiter = Box::pin(semaphore.acquire(1, Lane::Interactive.priority(3)));
	assert!(futures::poll!(waiter.as_mut()).is_pending());
	drop(a);
	assert!(futures::poll!(waiter.as_mut()).is_pending());
	drop(b);
	assert!(futures::poll!(waiter.as_mut()).is_pending());
	drop(c);
	drop(waiter.await);
	assert_eq!(semaphore.available_permits(), 1);
}

#[tokio::test]
async fn a_try_acquire_never_jumps_an_older_waiter_but_goes_ahead_of_younger_ones() {
	let semaphore = PrioritySemaphore::new(2);
	let held = semaphore.try_acquire(1, bulk(0)).expect("free");
	let mut older = Box::pin(semaphore.acquire(2, bulk(1)));
	assert!(futures::poll!(older.as_mut()).is_pending());
	assert!(semaphore.try_acquire(1, bulk(5)).is_none());
	drop(older);

	let mut younger = Box::pin(semaphore.acquire(2, bulk(7)));
	assert!(futures::poll!(younger.as_mut()).is_pending());
	let ahead = semaphore
		.try_acquire(1, bulk(5))
		.expect("ahead of a younger waiter");
	drop((held, ahead));
	drop(younger.await);
}

#[tokio::test]
async fn an_oldest_holder_takes_no_more_than_half_while_another_waits() {
	let semaphore = PrioritySemaphore::with_share(4, 1);
	let oldest = bulk(0);
	let held = [
		semaphore.try_acquire(1, oldest).expect("free"),
		semaphore.try_acquire(1, oldest).expect("free"),
	];
	let blocker = semaphore.try_acquire(1, bulk(9)).expect("free");
	let mut younger = Box::pin(semaphore.acquire(2, bulk(1)));
	let mut more = Box::pin(semaphore.acquire(1, oldest));
	assert!(futures::poll!(younger.as_mut()).is_pending());
	// half held while the younger one waits: the oldest's next waits behind it
	assert!(futures::poll!(more.as_mut()).is_pending());
	assert_eq!(semaphore.available_permits(), 1);

	drop(blocker);
	let younger_holds = younger.await;
	assert!(futures::poll!(more.as_mut()).is_pending());
	drop(younger_holds);
	drop(more.await);
	drop(held);
	assert_eq!(semaphore.available_permits(), 4);
}

/// Two holders under half each, with room for one more chunk: it goes to the older, not idle.
#[tokio::test]
async fn a_holder_under_half_crosses_it_rather_than_leave_a_chunk_idle() {
	let semaphore = PrioritySemaphore::with_share(10, 3);
	let held = [
		semaphore.try_acquire(3, bulk(0)).expect("free"),
		semaphore.try_acquire(3, bulk(1)).expect("free"),
	];
	let blocker = semaphore.try_acquire(4, bulk(9)).expect("free");
	let mut older = Box::pin(semaphore.acquire(3, bulk(0)));
	let mut younger = Box::pin(semaphore.acquire(3, bulk(1)));
	assert!(futures::poll!(older.as_mut()).is_pending());
	assert!(futures::poll!(younger.as_mut()).is_pending());

	drop(blocker);
	let more = older.await;
	assert!(futures::poll!(younger.as_mut()).is_pending());
	assert_eq!(semaphore.available_permits(), 1);
	drop((held, more));
	drop(younger.await);
}

#[tokio::test]
async fn a_lone_holder_leaves_the_reserve_to_whoever_comes_next() {
	let semaphore = PrioritySemaphore::with_share(4, 1);
	let held: Vec<_> = (0..3)
		.map(|_| semaphore.try_acquire(1, bulk(0)).expect("free"))
		.collect();
	assert!(semaphore.try_acquire(1, bulk(0)).is_none());
	let newcomer = semaphore.try_acquire(1, bulk(1)).expect("the reserve");
	drop((held, newcomer));
	assert_eq!(semaphore.available_permits(), 4);
}

#[test]
fn the_files_at_once_limit_admits_the_oldest_first() {
	let slots = Arc::new(FileSlots::new(cap(2)));
	let net = TransferNet::new(None);
	let [f0, f1, f2, f3, f4] = [0, 1, 2, 3, 4].map(|seq| slots.slot(seq));
	// first asked newest first: the newest two get in, as nobody older waits yet
	assert!(admitted(&f4, &net));
	assert!(admitted(&f3, &net));
	for waiting in [&f2, &f1, &f0] {
		assert!(!admitted(waiting, &net));
	}
	assert_eq!((slots.running(), slots.queued()), (2, 3));

	drop(f4);
	assert!(admitted(&f0, &net));
	assert!(!admitted(&f1, &net));
	drop(f3);
	assert!(admitted(&f1, &net));
	assert!(!admitted(&f2, &net));
	drop((f0, f1));
	assert!(admitted(&f2, &net));
	drop(f2);
	assert_eq!((slots.running(), slots.queued()), (0, 0));
}

#[test]
fn a_file_dropped_while_it_waits_leaves_the_line() {
	let slots = Arc::new(FileSlots::new(cap(1)));
	let net = TransferNet::new(None);
	let first = slots.slot(0);
	assert!(admitted(&first, &net));
	let waiting = slots.slot(1);
	assert!(!admitted(&waiting, &net));
	let last = slots.slot(2);
	assert!(!admitted(&last, &net));

	drop(waiting);
	assert_eq!(slots.queued(), 1);
	drop(first);
	assert!(admitted(&last, &net));
	drop(last);
	assert_eq!((slots.running(), slots.queued()), (0, 0));
}

#[test]
fn raising_the_limit_starts_the_waiting_and_lowering_it_lets_the_moving_finish() {
	let slots = Arc::new(FileSlots::new(cap(1)));
	let net = TransferNet::new(None);
	let files = [0, 1, 2].map(|seq| slots.slot(seq));
	assert_eq!(
		files.each_ref().map(|slot| admitted(slot, &net)),
		[true, false, false]
	);

	slots.set_cap(cap(3));
	assert_eq!((slots.running(), slots.queued()), (3, 0));

	slots.set_cap(cap(1));
	let late = slots.slot(3);
	assert!(!admitted(&late, &net));
	drop(files);
	assert!(admitted(&late, &net));

	slots.set_cap(None);
	let unlimited = [4, 5, 6, 7].map(|seq| slots.slot(seq));
	assert!(unlimited.iter().all(|slot| admitted(slot, &net)));
	assert_eq!(slots.running(), 5);
}

#[test]
fn a_paused_file_gives_its_slot_up_and_moves_on_past_the_limit_once_resumed() {
	let slots = Arc::new(FileSlots::new(cap(1)));
	let net = TransferNet::new(None);
	let mut clock = PauseClock::default();
	let paused = slots.slot(0);
	assert!(polled_with_pause(&mut clock, || admitted(&paused, &net)));
	let next = slots.slot(1);
	assert!(!admitted(&next, &net));

	clock.set(true);
	assert!(admitted(&next, &net));
	assert_eq!(slots.running(), 1);

	// it may hold memory the one that took its place waits for
	clock.set(false);
	assert_eq!(slots.running(), 2);
	drop((paused, next));
	assert_eq!(slots.running(), 0);
}

#[test]
fn a_file_paused_while_it_waits_leaves_the_line_and_takes_its_place_again_once_resumed() {
	let slots = Arc::new(FileSlots::new(cap(1)));
	let net = TransferNet::new(None);
	let first = slots.slot(0);
	assert!(admitted(&first, &net));
	let mut clock = PauseClock::default();
	let paused = slots.slot(1);
	assert!(!polled_with_pause(&mut clock, || admitted(&paused, &net)));
	let behind = slots.slot(2);
	assert!(!admitted(&behind, &net));

	clock.set(true);
	drop(first);
	// the paused one waits out of line: the one behind it moves
	assert!(admitted(&behind, &net));
	clock.set(false);
	assert!(!admitted(&paused, &net));
	drop(behind);
	assert!(admitted(&paused, &net));
}

/// A file waiting for a slot counts as its transfer waiting at once, and in its group once the
/// wait has lasted, as a request's wait for a retry does.
#[tokio::test(start_paused = true)]
async fn a_file_waiting_for_its_turn_counts_as_its_transfer_waiting_and_in_its_group_once_it_lasts()
{
	let slots = Arc::new(FileSlots::new(cap(1)));
	let group = Arc::new(tokio::sync::watch::Sender::new(0));
	let moving = slots.slot(0);
	assert!(admitted(&moving, &TransferNet::new(None)));
	let net = TransferNet::in_group(None, Arc::clone(&group));
	let queued = slots.slot(1);
	let mut wait = Box::pin(queued.admitted(&net));
	assert!(futures::poll!(wait.as_mut()).is_pending());
	assert!(net.all_waiting());
	assert_eq!(*group.borrow(), 0);

	tokio::time::sleep(LONG_WAIT).await;
	assert!(futures::poll!(wait.as_mut()).is_pending());
	assert_eq!(*group.borrow(), 1);

	drop(moving);
	wait.await;
	assert!(!net.all_waiting());
	assert_eq!(*group.borrow(), 0);
}

/// A lasting wait for its turn beside a request in flight counts in the group only once the
/// request ends, and no more once another starts.
#[tokio::test(start_paused = true)]
async fn a_file_waiting_its_turn_beside_a_moving_request_counts_once_the_request_ends() {
	let group = Arc::new(tokio::sync::watch::Sender::new(0));
	let net = TransferNet::in_group(None, Arc::clone(&group));
	let request = net.request();
	let mut turn = Box::pin(net.wait_turn(std::future::pending::<()>()));
	assert!(futures::poll!(turn.as_mut()).is_pending());
	tokio::time::sleep(LONG_WAIT).await;
	assert!(futures::poll!(turn.as_mut()).is_pending());
	// a request of it still moves
	assert!(!net.all_waiting());
	assert_eq!(*group.borrow(), 0);

	drop(request);
	assert!(net.all_waiting());
	assert_eq!(*group.borrow(), 1);

	let again = net.request();
	assert!(!net.all_waiting());
	assert_eq!(*group.borrow(), 0);
	drop((again, turn));
	assert!(!net.all_waiting());
	assert_eq!(*group.borrow(), 0);
}
