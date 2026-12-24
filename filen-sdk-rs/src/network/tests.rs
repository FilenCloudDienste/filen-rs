use std::{
	sync::{Arc, Mutex},
	task::{Wake, Waker},
};

use tokio::time::{Duration, Instant};

use super::*;
use crate::job::test_support::controls;

/// A transfer and the states its observer heard, in order.
fn observed() -> (TransferNet, Arc<Mutex<Vec<TransferNetState>>>) {
	let heard = Arc::new(Mutex::new(Vec::new()));
	let sink = Arc::clone(&heard);
	let net = TransferNet::new(Some(Arc::new(move |state| {
		sink.lock().unwrap().push(state);
	})));
	(net, heard)
}

/// Takes the network away until the guard is dropped, a failed test included.
#[must_use]
fn offline() -> impl Drop {
	struct OnlineAgain;
	impl Drop for OnlineAgain {
		fn drop(&mut self) {
			set_online(true);
		}
	}
	set_online(false);
	OnlineAgain
}

fn heard(states: &Arc<Mutex<Vec<TransferNetState>>>) -> Vec<TransferNetState> {
	states.lock().unwrap().clone()
}

fn shared(clock: OutageClock) -> Arc<Mutex<OutageClock>> {
	Arc::new(Mutex::new(clock))
}

/// Fails an attempt of `clock`'s request that took `took` on the paused clock, as the policy
/// does.
async fn fail(clock: &mut OutageClock, net: &TransferNet, took: Duration) -> Option<Pause> {
	let start = AttemptStart::for_test(Instant::now(), is_online(), net.stopped());
	tokio::time::advance(took).await;
	clock.attempted(Some(start));
	clock.after_failure(net, ErrorKind::Reqwest)
}

/// A pause of `delay` with nothing to report.
fn pause(delay: Duration) -> Pause {
	Pause {
		delay,
		report: None,
		attempt: 1,
		kind: ErrorKind::Reqwest,
	}
}

#[test]
fn the_pause_doubles_from_a_second_up_to_its_cap() {
	let pauses: Vec<_> = (0..8).map(backoff).collect();
	assert_eq!(
		pauses,
		[1, 2, 4, 8, 16, 30, 30, 30].map(Duration::from_secs)
	);
	assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
}

#[test]
fn a_jittered_pause_is_between_half_and_all_of_it() {
	for _ in 0..1000 {
		let pause = jittered(Duration::from_secs(30));
		assert!(pause >= Duration::from_secs(15) && pause <= Duration::from_secs(30));
	}
}

#[tokio::test(start_paused = true)]
async fn a_request_failing_online_gives_up_once_its_budget_is_spent() {
	let net = TransferNet::new(None);
	let mut clock = OutageClock::default();
	let mut retries = 0u32;
	while let Some(pause) = fail(&mut clock, &net, Duration::from_secs(1)).await {
		assert!(pause.delay <= MAX_BACKOFF);
		retries += 1;
	}
	// the last attempt's own second is charged on top
	assert!(clock.stretch() <= TRANSFER_RETRY_BUDGET + Duration::from_secs(1));
	assert!(clock.stretch() > TRANSFER_RETRY_BUDGET - MAX_BACKOFF - Duration::from_secs(1));
	assert!((30..=80).contains(&retries), "{retries} retries");
}

/// An attempt is charged all of its time: one that times out after a long deadline spends that
/// much of the budget.
#[tokio::test(start_paused = true)]
async fn a_long_attempt_is_charged_in_full() {
	let net = TransferNet::new(None);
	let mut clock = OutageClock::default();
	fail(&mut clock, &net, Duration::from_secs(776))
		.await
		.unwrap();
	assert!(clock.stretch() >= Duration::from_secs(776));
	assert!(
		fail(&mut clock, &net, Duration::from_secs(776))
			.await
			.is_none()
	);
}

/// The time an attempt's transfer was stopped (paused by the host) is not charged.
#[tokio::test(start_paused = true)]
async fn the_time_a_transfer_was_stopped_is_not_charged() {
	let net = TransferNet::new(None);
	let mut clock = OutageClock::default();
	let start = AttemptStart::for_test(Instant::now(), true, net.stopped());
	tokio::time::advance(Duration::from_secs(10)).await;
	// two timers of the transfer found the same stop of almost an hour: it counts once
	let due = Instant::now();
	tokio::time::advance(Duration::from_secs(3590)).await;
	net.note_stopped(due, Instant::now());
	net.note_stopped(due, Instant::now());
	clock.attempted(Some(start));
	clock.after_failure(&net, ErrorKind::Reqwest).unwrap();
	assert!(
		clock.stretch() <= Duration::from_secs(11),
		"{:?}",
		clock.stretch()
	);
}

/// Another request's answer starts the budget over, but not this request's pauses: one that keeps
/// failing beside answered ones goes on backing off.
#[tokio::test(start_paused = true)]
async fn an_answered_request_of_the_transfer_starts_only_the_budget_over() {
	let net = TransferNet::new(None);
	let mut clock = OutageClock::default();
	for _ in 0..5 {
		fail(&mut clock, &net, Duration::from_secs(1))
			.await
			.unwrap();
	}
	assert!(clock.stretch() > Duration::ZERO);
	net.note_answered();
	let pause = fail(&mut clock, &net, Duration::from_secs(1))
		.await
		.unwrap();
	assert!(pause.delay >= Duration::from_secs(15));
	assert_eq!(clock.retries(), 6);
	assert!(clock.stretch() <= Duration::from_secs(32));
}

#[tokio::test(start_paused = true)]
async fn offline_failures_spend_no_budget_and_do_not_grow_the_pause() {
	let _offline = offline();
	let net = TransferNet::new(None);
	let mut clock = OutageClock::default();
	for _ in 0..10_000 {
		let pause = fail(&mut clock, &net, Duration::from_secs(1))
			.await
			.unwrap();
		assert_eq!(pause.delay, Duration::ZERO);
		assert_eq!(pause.report, Some(TransferNetState::WaitingForNetwork));
	}
	assert_eq!(clock.stretch(), Duration::ZERO);
	assert_eq!(clock.retries(), 0);
}

/// Back online after an outage, the pauses start over.
#[tokio::test(start_paused = true)]
async fn the_pauses_start_over_after_an_outage() {
	let net = TransferNet::new(None);
	let mut clock = OutageClock::default();
	for _ in 0..6 {
		fail(&mut clock, &net, Duration::ZERO).await.unwrap();
	}
	{
		let _offline = offline();
		fail(&mut clock, &net, Duration::ZERO).await.unwrap();
	}
	let pause = fail(&mut clock, &net, Duration::ZERO).await.unwrap();
	assert!(pause.delay <= Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn offline_the_wait_ends_with_a_probe_a_minute_later() {
	let _offline = offline();
	let net = TransferNet::new(None);
	let clock = shared(OutageClock::default());
	let pause = clock
		.lock()
		.unwrap()
		.after_failure(&net, ErrorKind::Reqwest)
		.unwrap();
	let begin = Instant::now();
	wait_out(net.clone(), pause).await;
	assert_eq!(begin.elapsed(), OFFLINE_PROBE_INTERVAL);
	assert_eq!(clock.lock().unwrap().total(&net), OFFLINE_PROBE_INTERVAL);
	assert_eq!(clock.lock().unwrap().stretch(), Duration::ZERO);
}

/// Offline, one request of a transfer probes; the others wait for the network, with no timer of
/// their own, and take over when the prober is gone.
#[tokio::test(start_paused = true)]
async fn offline_one_request_probes_for_its_transfer() {
	let _offline = offline();
	let net = TransferNet::new(None);
	let offline_pause = || Pause {
		delay: Duration::ZERO,
		report: Some(TransferNetState::WaitingForNetwork),
		attempt: 0,
		kind: ErrorKind::Reqwest,
	};
	let mut prober = Box::pin(wait_out(net.clone(), offline_pause()));
	let mut other = Box::pin(wait_out(net.clone(), offline_pause()));
	assert!(futures::poll!(prober.as_mut()).is_pending());
	assert!(futures::poll!(other.as_mut()).is_pending());
	tokio::time::advance(OFFLINE_PROBE_INTERVAL).await;
	assert!(futures::poll!(prober.as_mut()).is_ready());
	assert!(
		futures::poll!(other.as_mut()).is_pending(),
		"it waits for the prober"
	);
	// the prober is gone (its probe sent): the other takes over and probes a minute later
	tokio::time::advance(OFFLINE_PROBE_INTERVAL - Duration::from_secs(1)).await;
	assert!(futures::poll!(other.as_mut()).is_pending());
	tokio::time::advance(Duration::from_secs(1)).await;
	assert!(futures::poll!(other.as_mut()).is_ready());
}

#[tokio::test(start_paused = true)]
async fn offline_the_wait_ends_as_the_network_returns_and_says_so() {
	let (net, states) = observed();
	let clock = shared(OutageClock::default());
	let pause = {
		let _offline = offline();
		set_online(false);
		clock
			.lock()
			.unwrap()
			.after_failure(&net, ErrorKind::Reqwest)
			.unwrap()
	};
	set_online(false);
	let begin = Instant::now();
	let returning = async {
		sleep(Duration::from_secs(5)).await;
		set_online(true);
	};
	tokio::join!(wait_out(net, pause), returning);
	assert_eq!(begin.elapsed(), Duration::from_secs(5));
	let states = heard(&states);
	assert_eq!(states[0], TransferNetState::WaitingForNetwork);
	assert!(matches!(
		states[1],
		TransferNetState::Retrying { next_in_ms: 0, .. }
	));
}

#[tokio::test(start_paused = true)]
async fn going_offline_during_a_pause_waits_for_the_network_instead() {
	let (net, states) = observed();
	let begin = Instant::now();
	let outage = async {
		sleep(Duration::from_secs(2)).await;
		set_online(false);
		sleep(Duration::from_secs(40)).await;
		set_online(true);
	};
	tokio::join!(wait_out(net, pause(Duration::from_secs(20))), outage);
	// sent again as the network returned, not once the pause was over
	assert_eq!(begin.elapsed(), Duration::from_secs(42));
	assert_eq!(heard(&states)[0], TransferNetState::WaitingForNetwork);
}

#[tokio::test(start_paused = true)]
async fn waits_offline_count_towards_the_cap_until_it_ends_the_request() {
	let _offline = offline();
	let net = TransferNet::new(None);
	let clock = shared(OutageClock::default());
	let mut waits = 0u32;
	loop {
		let pause = {
			let mut clock = clock.lock().unwrap();
			clock.start_attempt(&net);
			clock.after_failure(&net, ErrorKind::Reqwest)
		};
		let Some(pause) = pause else {
			break;
		};
		wait_out(net.clone(), pause).await;
		waits += 1;
	}
	// a probe a minute for a day
	assert_eq!(waits, 24 * 60);
	assert!(clock.lock().unwrap().total(&net) >= TRANSFER_RETRY_CAP);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_wait_is_no_longer_counted() {
	let _offline = offline();
	let net = TransferNet::new(None);
	let mut waiting = net.waiting();
	let mut wait = Box::pin(wait_out(
		net.clone(),
		Pause {
			delay: Duration::ZERO,
			report: Some(TransferNetState::WaitingForNetwork),
			attempt: 0,
			kind: ErrorKind::Reqwest,
		},
	));
	assert!(futures::poll!(wait.as_mut()).is_pending());
	assert_eq!(*net.waiting().borrow(), 1);
	assert!(net.waited_within(Duration::ZERO));
	drop(wait);
	assert_eq!(*waiting.borrow_and_update(), 0);
	assert!(
		net.waited_within(Duration::from_secs(1)),
		"it waited just now"
	);
}

#[tokio::test(start_paused = true)]
async fn the_observer_hears_each_change_once_from_the_second_retry() {
	let (net, states) = observed();
	let mut clock = OutageClock::default();
	let first = fail(&mut clock, &net, Duration::ZERO).await.unwrap();
	assert_eq!(first.report, None);
	for _ in 0..3 {
		let pause = fail(&mut clock, &net, Duration::ZERO).await.unwrap();
		wait_out(net.clone(), pause).await;
	}
	net.note_answered();
	net.note_answered();
	let states = heard(&states);
	assert_eq!(states.len(), 2, "{states:?}");
	assert!(matches!(
		states[0],
		TransferNetState::Retrying {
			attempt: 2,
			error_kind: ErrorKind::Reqwest,
			..
		}
	));
	assert_eq!(states[1], TransferNetState::Resumed);
}

/// A sibling's answer while a request still waits is no resumption: it comes once none waits.
#[tokio::test(start_paused = true)]
async fn resumed_waits_for_every_request_to_stop_waiting() {
	let (net, states) = observed();
	let mut wait = Box::pin(wait_out(
		net.clone(),
		Pause {
			report: Some(TransferNetState::Retrying {
				attempt: 2,
				next_in_ms: 30_000,
				error_kind: ErrorKind::Reqwest,
			}),
			..pause(Duration::from_secs(30))
		},
	));
	assert!(futures::poll!(wait.as_mut()).is_pending());
	net.note_answered();
	assert_eq!(heard(&states).len(), 1);
	drop(wait);
	net.note_answered();
	assert_eq!(heard(&states)[1], TransferNetState::Resumed);
}

/// A transfer that ends while its observer last heard of a wait says so.
#[tokio::test(start_paused = true)]
async fn a_transfer_ending_in_a_wait_says_it_ended() {
	let (net, states) = observed();
	let wait = wait_out(
		net.clone(),
		Pause {
			report: Some(TransferNetState::WaitingForNetwork),
			..pause(Duration::from_secs(30))
		},
	);
	let mut wait = Box::pin(wait);
	assert!(futures::poll!(wait.as_mut()).is_pending());
	drop(wait);
	drop(net);
	assert_eq!(
		heard(&states),
		[TransferNetState::WaitingForNetwork, TransferNetState::Ended]
	);
	// one that never waited says nothing
	let (net, states) = observed();
	drop(net);
	assert!(heard(&states).is_empty());
}

/// A transfer counts in its group once a wait of it has lasted, or at once while offline, and
/// while any of them lasts.
#[tokio::test(start_paused = true)]
async fn a_transfer_counts_in_its_group_once_a_wait_lasts() {
	let group = Arc::new(watch::Sender::new(0));
	let net = TransferNet::in_group(None, Arc::clone(&group));
	let mut short = Box::pin(wait_out(net.clone(), pause(Duration::from_secs(1))));
	assert!(futures::poll!(short.as_mut()).is_pending());
	assert_eq!(
		*group.borrow(),
		0,
		"a first retry's pause is no lasting wait"
	);
	short.await;
	let mut waits: Vec<_> = (0..3)
		.map(|_| Box::pin(wait_out(net.clone(), pause(Duration::from_secs(30)))))
		.collect();
	for wait in &mut waits {
		assert!(futures::poll!(wait.as_mut()).is_pending());
	}
	assert_eq!(*group.borrow(), 0);
	tokio::time::advance(LONG_WAIT).await;
	for wait in &mut waits {
		assert!(futures::poll!(wait.as_mut()).is_pending());
	}
	assert_eq!(*group.borrow(), 1);
	waits.truncate(1);
	assert_eq!(*group.borrow(), 1);
	waits.clear();
	assert_eq!(*group.borrow(), 0);
	let _offline = offline();
	let mut offline_wait = Box::pin(wait_out(net.clone(), pause(Duration::ZERO)));
	assert!(futures::poll!(offline_wait.as_mut()).is_pending());
	assert_eq!(*group.borrow(), 1, "offline counts at once");
}

/// Every request of a transfer waits only when none of those in flight moves.
#[tokio::test(start_paused = true)]
async fn all_waiting_needs_every_request_in_flight_to_wait() {
	let net = TransferNet::new(None);
	let (_first, _second) = (net.request(), net.request());
	let mut wait = Box::pin(wait_out(net.clone(), pause(Duration::from_secs(30))));
	assert!(futures::poll!(wait.as_mut()).is_pending());
	assert!(!net.all_waiting());
	let mut other = Box::pin(wait_out(net.clone(), pause(Duration::from_secs(30))));
	assert!(futures::poll!(other.as_mut()).is_pending());
	assert!(net.all_waiting());
}

#[test]
fn a_return_from_an_outage_moves_the_epoch_and_an_answer_brings_the_network_back_alone() {
	let before = state();
	assert!(before.online);
	set_online(true);
	assert_eq!(state(), before);
	set_online(false);
	assert_eq!(state().epoch, before.epoch);
	// an answer: online again, the epoch left alone
	note_answered();
	assert!(state().online);
	assert_eq!(state().epoch, before.epoch);
}

#[tokio::test(start_paused = true)]
async fn only_a_return_after_a_real_outage_moves_the_epoch() {
	let epoch = state().epoch;
	set_online(false);
	tokio::time::advance(Duration::from_secs(1)).await;
	set_online(true);
	assert_eq!(state().epoch, epoch, "a blip");
	let mut returned = Box::pin(returned());
	set_online(false);
	tokio::time::advance(ABANDON_AFTER_OFFLINE).await;
	assert!(futures::poll!(returned.as_mut()).is_pending());
	set_online(true);
	assert_eq!(state().epoch, epoch + 1);
	assert!(futures::poll!(returned.as_mut()).is_ready());
}

#[test]
fn a_retry_goes_to_another_host_of_the_same_kind() {
	for _ in 0..100 {
		let next = rotated_host("ingest.filen.io").unwrap();
		assert_ne!(next, "ingest.filen.io");
		assert!(next.starts_with("ingest."));
		let next = rotated_host("egest.filen-3.net").unwrap();
		assert_ne!(next, "egest.filen-3.net");
		assert!(next.starts_with("egest."));
	}
	assert_eq!(rotated_host("gateway.filen.io"), None);
	assert_eq!(rotated_host("127.0.0.1"), None);
	// only the hosts themselves, not names that merely start like them
	assert_eq!(rotated_host("ingest.example.com"), None);
	assert_eq!(rotated_host("egest.filen.io.evil"), None);
}

#[tokio::test]
async fn a_scoped_future_sees_its_transfer_and_nothing_outside_it() {
	assert!(TransferNet::current().is_none());
	let net = TransferNet::new(None);
	let seen = net
		.clone()
		.scope(async {
			tokio::task::yield_now().await;
			TransferNet::current()
		})
		.await
		.unwrap();
	assert!(seen.is(&net));
	assert!(TransferNet::current().is_none());
	let within = TransferNet::within(None, async { TransferNet::current() });
	assert!(net.scope(within).await.is_none());
}

/// A return from an outage ends the requests sent before it began, not a probe sent during it.
#[tokio::test(start_paused = true)]
async fn a_return_ends_only_the_requests_sent_before_the_outage() {
	let mut before = Box::pin(returned());
	tokio::time::advance(Duration::from_secs(1)).await;
	set_online(false);
	tokio::time::advance(Duration::from_secs(1)).await;
	let mut probe = Box::pin(returned());
	assert!(futures::poll!(before.as_mut()).is_pending());
	tokio::time::advance(ABANDON_AFTER_OFFLINE).await;
	set_online(true);
	assert!(futures::poll!(before.as_mut()).is_ready());
	assert!(futures::poll!(probe.as_mut()).is_pending());
}

/// An answer that brought the network back leaves the requests in flight alone; the host's word
/// that it is back then ends those sent before the outage, and only those.
#[tokio::test(start_paused = true)]
async fn the_hosts_word_after_an_answer_ends_the_requests_from_before_the_outage() {
	let mut before = Box::pin(returned());
	tokio::time::advance(Duration::from_secs(1)).await;
	set_online(false);
	tokio::time::advance(ABANDON_AFTER_OFFLINE).await;
	note_answered();
	assert!(futures::poll!(before.as_mut()).is_pending());
	tokio::time::advance(Duration::from_secs(1)).await;
	let mut after = Box::pin(returned());
	set_online(true);
	assert!(futures::poll!(before.as_mut()).is_ready());
	assert!(futures::poll!(after.as_mut()).is_pending());
}

/// A blip of the host's right after an answer brought the network back still confirms that
/// return: the requests sent before the outage are ended.
#[tokio::test(start_paused = true)]
async fn a_host_blip_after_an_answer_confirms_the_return() {
	let mut before = Box::pin(returned());
	tokio::time::advance(Duration::from_secs(1)).await;
	set_online(false);
	tokio::time::advance(ABANDON_AFTER_OFFLINE).await;
	note_answered();
	set_online(false);
	tokio::time::advance(Duration::from_secs(1)).await;
	assert!(futures::poll!(before.as_mut()).is_pending());
	set_online(true);
	assert!(futures::poll!(before.as_mut()).is_ready());
	assert_eq!(state().unconfirmed_outage, None);
}

/// The time the host paused a transfer is charged to no budget, however long the pause and
/// whenever its attempt fails.
#[tokio::test(start_paused = true)]
async fn time_the_host_paused_a_transfer_is_not_charged() {
	let net = TransferNet::new(None);
	let mut pause = PauseClock::default();
	let start = polled_with_pause(&mut pause, || net.attempt_start());
	tokio::time::advance(Duration::from_secs(10)).await;
	pause.set(true);
	tokio::time::advance(Duration::from_secs(600)).await;
	pause.set(false);
	tokio::time::advance(Duration::from_secs(5)).await;
	let mut clock = OutageClock::default();
	polled_with_pause(&mut pause, || {
		clock.attempted(Some(start));
		clock.after_failure(&net, ErrorKind::Reqwest)
	})
	.unwrap();
	// the attempt's 15 s and the first pause, at most a second
	assert!(clock.stretch() >= Duration::from_secs(15));
	assert!(clock.stretch() <= Duration::from_secs(16));
}

/// Two tasks spawned off a future its host pauses, by the signal that pauses it: one started
/// before the pause, one not.
#[tokio::test(start_paused = true)]
async fn a_task_drained_while_paused_goes_on_only_if_it_started() {
	let (pause, signal) = watch::channel(false);
	let (started, waiting) = Pausable::new(
		async {
			let wait = || sleep(Duration::from_secs(10));
			(
				tokio::spawn(Pausable::draining(wait(), host_pause())),
				Pausable::draining(wait(), host_pause()),
			)
		},
		Some(signal),
	)
	.await;
	sleep(Duration::from_secs(5)).await;
	pause.send(true).unwrap();
	let waiting = tokio::spawn(waiting);
	sleep(Duration::from_secs(600)).await;
	assert!(started.is_finished());
	assert!(!waiting.is_finished());
	pause.send(false).unwrap();
	waiting.await.unwrap();
}

/// The pause wakes what waits for it one after the other: woken by another of them, which hears of
/// the pause first, the future is polled before the pause wakes it.
#[test]
fn a_future_woken_ahead_of_its_pause_is_paused_all_the_same() {
	struct OnWake(Box<dyn Fn() + Send + Sync>);
	impl Wake for OnWake {
		fn wake(self: Arc<Self>) {
			(self.0)();
		}
	}
	let (pause, signal) = watch::channel(false);
	let polls = Arc::new(AtomicUsize::new(0));
	let polled = Arc::clone(&polls);
	let fut = std::future::poll_fn(move |_| {
		polled.fetch_add(1, Ordering::SeqCst);
		Poll::<()>::Pending
	});
	let paused = Arc::new(Mutex::new(Box::pin(Pausable::new(
		fut,
		Some(signal.clone()),
	))));
	let poll = {
		let paused = Arc::clone(&paused);
		move || {
			let mut paused = paused.lock().unwrap();
			let cx = &mut Context::from_waker(Waker::noop());
			assert!(paused.as_mut().poll(cx).is_pending());
		}
	};
	let waker = Waker::from(Arc::new(OnWake(Box::new(poll.clone()))));
	// tokio spreads the waits over a few lists at random: enough of them that some are woken first
	let mut waits: Vec<_> = std::iter::repeat_n(signal, 64)
		.map(|mut signal| Box::pin(async move { signal.changed().await }))
		.collect();
	for wait in &mut waits {
		let cx = &mut Context::from_waker(&waker);
		assert!(wait.as_mut().poll(cx).is_pending());
	}
	poll();
	assert_eq!(polls.load(Ordering::SeqCst), 1);

	pause.send(true).unwrap();
	assert_eq!(polls.load(Ordering::SeqCst), 1);
}

/// The requests a paused transfer has in flight may fail for as long as the pause lasts, online
/// or not, and it still has all of its budget once resumed.
#[tokio::test(start_paused = true)]
async fn what_fails_of_a_paused_transfer_is_charged_to_no_budget() {
	let (pause, _cancel, control) = controls();
	let net = TransferNet {
		pause: Some(control),
		..TransferNet::new(None)
	};
	let mut clock = OutageClock::default();
	pause.send(true).unwrap();
	for _ in 0..10 {
		let pause = fail(&mut clock, &net, TRANSFER_RETRY_BUDGET).await;
		wait_out(net.clone(), pause.expect("a pause never fails it")).await;
	}
	{
		let _offline = offline();
		let pause = fail(&mut clock, &net, Duration::from_secs(1)).await;
		wait_out(net.clone(), pause.expect("a pause never fails it")).await;
	}
	assert_eq!(clock.total(&net), Duration::ZERO);

	pause.send(false).unwrap();
	assert!(
		fail(&mut clock, &net, TRANSFER_RETRY_BUDGET)
			.await
			.is_none()
	);
}

/// A wait for memory that is granted while the transfer is paused does not hold it.
#[tokio::test(start_paused = true)]
async fn a_wait_of_a_paused_transfer_is_dropped_and_made_anew_once_resumed() {
	let (pause, _cancel, control) = controls();
	let net = TransferNet {
		pause: Some(control),
		..TransferNet::new(None)
	};
	let memory = tokio::sync::Semaphore::new(1);
	let held = memory.acquire().await.unwrap();
	let mut wait = Box::pin(net.unless_paused(|| memory.acquire()));
	assert!(futures::poll!(wait.as_mut()).is_pending());
	pause.send(true).unwrap();
	drop(held);
	assert!(futures::poll!(wait.as_mut()).is_pending());
	assert_eq!(memory.available_permits(), 1);

	pause.send(false).unwrap();
	let _held = wait.await.unwrap();
	assert_eq!(memory.available_permits(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_paused_future_moves_on_once_nothing_can_resume_it() {
	let (pause, signal) = watch::channel(true);
	let mut paused = Box::pin(Pausable::new(std::future::ready(7), Some(signal)));
	assert!(futures::poll!(paused.as_mut()).is_pending());
	drop(pause);
	assert_eq!(paused.await, 7);
}

/// A timer that fires late across a host's pause finds a stretch the pause already counts: every
/// moment is charged to no budget once, not twice.
#[tokio::test(start_paused = true)]
async fn a_timer_firing_late_across_a_pause_counts_the_pause_once() {
	let net = TransferNet::new(None);
	let mut pause = PauseClock::default();
	let start = polled_with_pause(&mut pause, || net.attempt_start());
	tokio::time::advance(Duration::from_secs(10)).await;
	let due = Instant::now();
	pause.set(true);
	tokio::time::advance(Duration::from_secs(600)).await;
	pause.set(false);
	// the timer due at the pause's start is polled only now
	polled_with_pause(&mut pause, || net.note_stopped(due, Instant::now()));
	tokio::time::advance(Duration::from_secs(5)).await;
	let mut clock = OutageClock::default();
	polled_with_pause(&mut pause, || {
		assert_eq!(net.stopped(), Duration::from_secs(600));
		clock.attempted(Some(start));
		clock.after_failure(&net, ErrorKind::Reqwest)
	})
	.unwrap();
	assert!(clock.stretch() >= Duration::from_secs(15));
	assert!(clock.stretch() <= Duration::from_secs(16));
}

/// Stretches the timers found a transfer stopped for are counted once, in whatever order.
#[tokio::test(start_paused = true)]
async fn overlapping_stops_count_once_in_any_order() {
	let net = TransferNet::new(None);
	let base = Instant::now();
	let at = |secs| base + Duration::from_secs(secs);
	net.note_stopped(at(10), at(20));
	net.note_stopped(at(5), at(15));
	net.note_stopped(at(30), at(40));
	net.note_stopped(at(12), at(18));
	assert_eq!(net.stopped(), Duration::from_secs(25));
}

/// Offline time counts once for the transfer, whichever of its requests probes.
#[tokio::test(start_paused = true)]
async fn offline_time_counts_once_for_the_transfer() {
	let _offline = offline();
	let net = TransferNet::new(None);
	let waits: Vec<_> = (0..4)
		.map(|_| {
			Box::pin(wait_out(
				net.clone(),
				Pause {
					delay: Duration::ZERO,
					report: None,
					attempt: 0,
					kind: ErrorKind::Reqwest,
				},
			))
		})
		.collect();
	futures::future::join_all(waits.into_iter().map(|wait| async move {
		let mut wait = wait;
		loop {
			if futures::poll!(wait.as_mut()).is_ready() {
				return;
			}
			tokio::time::advance(Duration::from_secs(1)).await;
		}
	}))
	.await;
	assert!(net.offline() <= OFFLINE_PROBE_INTERVAL * 4);
	assert!(net.offline() >= OFFLINE_PROBE_INTERVAL);
}
