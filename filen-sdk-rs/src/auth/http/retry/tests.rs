use std::{
	future::Future,
	pin::Pin,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Context, Poll},
};

use tokio::time::Duration;
use tower::{Layer, Service, ServiceExt, retry::Policy};

use super::{
	AttemptErrorKind, MAX_CONNECT_RETRIES, MAX_LOST_TRANSPORT_RETRIES, MAX_RETRIES,
	OnFailedAttemptLayer, Replayable, RetryError, RetryMapLayer, RetryPolicy,
};
use crate::{
	ErrorKind,
	auth::http::{test_support::pauses, tower_wasm_time::tps_budget::TpsBudget},
	network::{MAX_BACKOFF, TRANSFER_RETRY_BUDGET, TransferNet},
};

impl AttemptErrorKind for () {
	fn attempt_error_kind(&self) -> ErrorKind {
		ErrorKind::Reqwest
	}
}

impl AttemptErrorKind for &'static str {
	fn attempt_error_kind(&self) -> ErrorKind {
		ErrorKind::Reqwest
	}
}

/// The request most tests here send: one that cannot be sent a second time, which is how every
/// class behaved before a request could say otherwise.
impl Replayable for () {
	fn is_replay_safe(&self) -> bool {
		false
	}

	fn transfer(&self) -> Option<&TransferNet> {
		None
	}

	fn rotate_host(&mut self) -> Option<&'static str> {
		None
	}
}

/// A chunk of a transfer: it can be sent a second time, is waited for while the network is away,
/// and counts the hosts it was pointed at.
#[derive(Clone)]
struct Chunk(TransferNet, Arc<AtomicUsize>);

impl Chunk {
	fn new() -> Self {
		Self(TransferNet::new(None), Arc::default())
	}
}

impl Replayable for Chunk {
	fn is_replay_safe(&self) -> bool {
		true
	}

	fn transfer(&self) -> Option<&TransferNet> {
		Some(&self.0)
	}

	fn rotate_host(&mut self) -> Option<&'static str> {
		self.1.fetch_add(1, Ordering::SeqCst);
		None
	}
}

/// A request that can be sent a second time and is no chunk of a transfer: a read of the API.
#[derive(Clone)]
struct Read;

impl Replayable for Read {
	fn is_replay_safe(&self) -> bool {
		true
	}

	fn transfer(&self) -> Option<&TransferNet> {
		None
	}

	fn rotate_host(&mut self) -> Option<&'static str> {
		None
	}
}

/// A [`Read`] that counts how often it is asked whether it can be sent a second time.
#[derive(Clone)]
struct Asked(Arc<AtomicUsize>);

impl Replayable for Asked {
	fn is_replay_safe(&self) -> bool {
		self.0.fetch_add(1, Ordering::SeqCst);
		true
	}

	fn transfer(&self) -> Option<&TransferNet> {
		None
	}

	fn rotate_host(&mut self) -> Option<&'static str> {
		None
	}
}

const CONNECT_PAUSES: [Duration; 3] = [
	Duration::from_millis(200),
	Duration::from_millis(400),
	Duration::from_millis(800),
];

/// Checks the pauses a chunk was sent again after: each doubling up to [`MAX_BACKOFF`], less
/// its jitter, and all of them within the transfer's budget, which they nearly spend.
fn assert_transfer_schedule(pauses: &[Duration]) {
	for (retry, pause) in pauses.iter().enumerate() {
		let nominal = Duration::from_secs(1u64 << retry.min(5)).min(MAX_BACKOFF);
		assert!(
			// the timers round a pause up to the millisecond
			*pause >= nominal / 2 && *pause <= nominal + Duration::from_millis(1),
			"retry {retry} paused {pause:?}"
		);
	}
	let total: Duration = pauses.iter().sum();
	assert!(
		total <= TRANSFER_RETRY_BUDGET + Duration::from_secs(1),
		"{total:?}"
	);
	assert!(total > TRANSFER_RETRY_BUDGET - MAX_BACKOFF, "{total:?}");
}

/// A single request that always fails with a retryable error must give up after `MAX_RETRIES`
/// retries — even though the budget (with its constant `reserve` floor) would otherwise keep
/// permitting them. This is the guard against the infinite-retry hang.
#[test]
fn caps_retries_per_request() {
	let mut policy = RetryPolicy::new(TpsBudget::default());
	let mut granted = 0u32;
	// Ask far more times than the cap; the default budget's reserve easily covers MAX_RETRIES
	// withdrawals, so the cap (not the budget) is what stops us.
	for _ in 0..(MAX_RETRIES + 50) {
		let mut result: Result<(), RetryError<()>> = Err(RetryError::Retry(()));
		match policy.retry(&mut (), &mut result) {
			Some(_) => granted += 1,
			None => break,
		}
	}
	assert_eq!(granted, MAX_RETRIES);
}

/// A successful result never asks to retry (and tops up the budget).
#[test]
fn success_does_not_retry() {
	let mut policy = RetryPolicy::new(TpsBudget::default());
	let mut result: Result<(), RetryError<()>> = Ok(());
	assert!(policy.retry(&mut (), &mut result).is_none());
}

/// A `NoRetry`-tagged error is never retried, regardless of remaining budget/attempts.
#[test]
fn no_retry_error_is_not_retried() {
	let mut policy = RetryPolicy::new(TpsBudget::default());
	let mut result: Result<(), RetryError<()>> = Err(RetryError::NoRetry(()));
	assert!(policy.retry(&mut (), &mut result).is_none());
}

/// The pre-send connect class pays an escalating pause and is capped far below `MAX_RETRIES`,
/// because each of its retries sleeps: retryability alone would buy ten instant re-lookups —
/// tens of milliseconds — against a resolver that is out for longer than that, while a device
/// that is genuinely offline must not spend ten backoffs before the error surfaces.
#[tokio::test(start_paused = true)]
async fn connect_backoff_escalates_and_is_capped() {
	let mut policy = RetryPolicy::new(TpsBudget::default());
	let start = tokio::time::Instant::now();
	let mut granted = 0u32;
	for _ in 0..(MAX_CONNECT_RETRIES + 5) {
		let mut result: Result<(), RetryError<()>> = Err(RetryError::RetryAfterBackoff(()));
		match policy.retry(&mut (), &mut result) {
			Some(delay) => {
				delay.await;
				granted += 1;
			}
			None => break,
		}
	}
	assert_eq!(granted, MAX_CONNECT_RETRIES);
	assert_eq!(
		start.elapsed(),
		Duration::from_millis(1400),
		"200ms + 400ms + 800ms: the class rides out ~1.4s of outage and no more"
	);
}

/// The instant classes keep their zero delay: a stale-pool retry must re-issue immediately, so
/// the `Left` branch resolves without ever touching a timer.
#[tokio::test(start_paused = true)]
async fn immediate_retry_does_not_sleep() {
	let mut policy = RetryPolicy::new(TpsBudget::default());
	let start = tokio::time::Instant::now();
	let mut result: Result<(), RetryError<()>> = Err(RetryError::Retry(()));
	policy
		.retry(&mut (), &mut result)
		.expect("a retryable error must be retried")
		.await;
	assert_eq!(start.elapsed(), Duration::ZERO);
}

/// The two caps are independent, so a request that burns the slow class still has its instant
/// attempts left (a DNS blip followed by a stale pooled connection is one request, two causes).
#[tokio::test(start_paused = true)]
async fn connect_cap_does_not_consume_the_immediate_cap() {
	let mut policy = RetryPolicy::new(TpsBudget::default());
	for _ in 0..MAX_CONNECT_RETRIES {
		let mut result: Result<(), RetryError<()>> = Err(RetryError::RetryAfterBackoff(()));
		policy
			.retry(&mut (), &mut result)
			.expect("within the connect cap")
			.await;
	}

	let mut exhausted: Result<(), RetryError<()>> = Err(RetryError::RetryAfterBackoff(()));
	assert!(
		policy.retry(&mut (), &mut exhausted).is_none(),
		"the connect cap is spent"
	);

	let mut immediate: Result<(), RetryError<()>> = Err(RetryError::Retry(()));
	assert!(
		policy.retry(&mut (), &mut immediate).is_some(),
		"but the instant cap is untouched"
	);
}

/// A failure that leaves open whether the request was processed is retried at once, under the
/// instant class's cap, for a request that can be sent a second time, and not at all for one
/// that cannot. A chunk of a transfer is retried on its transfer's budget.
#[tokio::test(start_paused = true)]
async fn an_ambiguous_failure_is_retried_only_for_a_replay_safe_request() {
	let ambiguous = || RetryError::RetryIfReplaySafe(());
	assert_eq!(pauses(Read, ambiguous).await, [Duration::ZERO; 10]);
	assert_transfer_schedule(&pauses(Chunk::new(), ambiguous).await);
	assert_eq!(pauses((), ambiguous).await, [Duration::ZERO; 0]);
}

/// A chunk of a transfer is sent again on every failure but a final one, within its transfer's
/// budget, after a pause that doubles up to its cap: a lost transport, a refused connect, an
/// instant class, a timeout.
#[tokio::test(start_paused = true)]
async fn a_chunk_of_a_transfer_is_retried_within_its_budget_on_every_failure_but_a_final_one() {
	for tag in [
		RetryError::Retry(()),
		RetryError::RetryLostTransport(()),
		RetryError::RetryAfterBackoff(()),
		RetryError::RetryIfTransfer(()),
	] {
		assert_transfer_schedule(&pauses(Chunk::new(), || tag.clone()).await);
	}
	assert_eq!(
		pauses(Chunk::new(), || RetryError::NoRetry(())).await,
		[Duration::ZERO; 0]
	);
}

/// A timeout, or a certificate a captive portal presented, is final for any request but a chunk
/// of a transfer.
#[tokio::test(start_paused = true)]
async fn a_transfer_only_failure_is_final_for_any_other_request() {
	let transfer_only = || RetryError::RetryIfTransfer(());
	assert_eq!(pauses(Read, transfer_only).await, [Duration::ZERO; 0]);
	assert_eq!(pauses((), transfer_only).await, [Duration::ZERO; 0]);
}

/// Each retry of a chunk goes to another host; a request of no transfer keeps its own.
#[tokio::test(start_paused = true)]
async fn each_retry_of_a_chunk_goes_to_another_host() {
	let chunk = Chunk::new();
	let retries = pauses(chunk.clone(), || RetryError::RetryLostTransport(())).await;
	assert_eq!(chunk.1.load(Ordering::SeqCst), retries.len());
}

/// An answered chunk is the transfer's progress, which starts every other chunk's budget over
/// but not its pauses: a chunk that keeps failing beside answered ones goes on backing off.
#[tokio::test(start_paused = true)]
async fn an_answered_chunk_starts_its_transfers_budget_over_but_not_the_others_pauses() {
	let chunk = Chunk::new();
	let mut failing = RetryPolicy::new(TpsBudget::default());
	let mut lost: Result<(), RetryError<()>> = Err(RetryError::RetryLostTransport(()));
	for _ in 0..4 {
		failing
			.retry(&mut chunk.clone(), &mut lost)
			.expect("within the budget")
			.await;
	}
	let mut answered: Result<(), RetryError<()>> = Ok(());
	assert!(
		RetryPolicy::new(TpsBudget::default())
			.retry(&mut chunk.clone(), &mut answered)
			.is_none()
	);
	let start = tokio::time::Instant::now();
	failing
		.retry(&mut chunk.clone(), &mut lost)
		.expect("within the budget")
		.await;
	// the fifth pause, 16 s less up to half of it
	assert!(start.elapsed() >= Duration::from_secs(8));
}

/// Under any other request that can be sent a second time it is retried at once, twice: enough
/// for a connection closed under the request, and over without a pause when the network is
/// what is gone. Under one that cannot, not at all.
#[tokio::test(start_paused = true)]
async fn a_lost_transport_is_retried_twice_at_once_for_a_request_of_no_transfer() {
	let lost = || RetryError::RetryLostTransport(());
	assert_eq!(pauses(Read, lost).await, [Duration::ZERO; 2]);
	assert_eq!(MAX_LOST_TRANSPORT_RETRIES, 2);
	assert_eq!(pauses((), lost).await, [Duration::ZERO; 0]);
}

/// A connect that keeps failing means the network is away for longer than a blip. A chunk of a
/// transfer waits it out within its budget. Any other request still gives up after the connect
/// class's pauses, also one that can be sent a second time: a device without a network hears so
/// promptly.
#[tokio::test(start_paused = true)]
async fn only_a_chunk_of_a_transfer_outlasts_the_connect_backoff() {
	let refused = || RetryError::RetryAfterBackoff(());
	assert_transfer_schedule(&pauses(Chunk::new(), refused).await);
	assert_eq!(pauses(Read, refused).await, CONNECT_PAUSES);
	assert_eq!(pauses((), refused).await, CONNECT_PAUSES);
}

/// A request is asked whether it can be sent a second time once, however many of its attempts
/// fail, and never while they succeed or fail in a way that does not depend on the answer.
#[tokio::test(start_paused = true)]
async fn a_request_is_asked_for_its_replay_safety_once_and_only_when_it_matters() {
	let asked = Arc::new(AtomicUsize::new(0));
	let mut request = Asked(Arc::clone(&asked));
	let mut policy = RetryPolicy::new(TpsBudget::default());

	let mut ok: Result<(), RetryError<()>> = Ok(());
	assert!(policy.retry(&mut request, &mut ok).is_none());
	let mut instant: Result<(), RetryError<()>> = Err(RetryError::Retry(()));
	assert!(policy.retry(&mut request, &mut instant).is_some());
	let mut connect: Result<(), RetryError<()>> = Err(RetryError::RetryAfterBackoff(()));
	assert!(policy.retry(&mut request, &mut connect).is_some());
	let mut last: Result<(), RetryError<()>> = Err(RetryError::NoRetry(()));
	assert!(policy.retry(&mut request, &mut last).is_none());
	assert_eq!(asked.load(Ordering::SeqCst), 0);

	for _ in 0..MAX_LOST_TRANSPORT_RETRIES {
		let mut ambiguous: Result<(), RetryError<()>> = Err(RetryError::RetryIfReplaySafe(()));
		assert!(policy.retry(&mut request, &mut ambiguous).is_some());
		let mut lost: Result<(), RetryError<()>> = Err(RetryError::RetryLostTransport(()));
		assert!(policy.retry(&mut request, &mut lost).is_some());
	}
	assert_eq!(asked.load(Ordering::SeqCst), 1);
}

/// How many instant retries `policy`'s shared budget still grants with the clock standing still,
/// asked as fresh requests so no per-request cap ends the count early.
fn instant_retries_left(policy: &RetryPolicy) -> u32 {
	let mut granted = 0;
	loop {
		// a request's own policy, as tower clones it: the shared budget, fresh caps
		let mut request = policy.clone();
		let mut result: Result<(), RetryError<()>> = Err(RetryError::Retry(()));
		if request.retry(&mut (), &mut result).is_none() {
			return granted;
		}
		granted += 1;
	}
}

/// How many requests fail together below: more than the web app's widest transfer pool.
const CONCURRENT_REQUESTS: usize = 160;

/// A network that goes away fails every request in flight at once. The retries of their lost
/// transports take nothing from the shared budget, a chunk's or any other request's, so it
/// still grants the requests that follow what it would have: charged, 160 requests would have
/// emptied it at their first retry.
#[tokio::test(start_paused = true)]
async fn lost_transport_retries_leave_the_shared_budget_untouched() {
	let policy = RetryPolicy::new(TpsBudget::default());
	let untouched = instant_retries_left(&RetryPolicy::new(TpsBudget::default()));
	assert_eq!(
		untouched, 100,
		"what the default budget grants at a standstill"
	);

	// The pauses are not awaited, so the clock stands still and nothing could refill.
	for _ in 0..CONCURRENT_REQUESTS {
		let (mut chunk, mut read) = (policy.clone(), policy.clone());
		let mut lost: Result<(), RetryError<()>> = Err(RetryError::RetryLostTransport(()));
		let mut request = Chunk::new();
		while chunk.retry(&mut request, &mut lost).is_some() {}
		while read.retry(&mut Read, &mut lost).is_some() {}
	}

	assert_eq!(instant_retries_left(&policy), untouched);
}

/// Fails every call with `error`, counting the calls.
#[derive(Clone)]
struct AlwaysFails {
	calls: Arc<AtomicUsize>,
	error: RetryError<&'static str>,
}

impl<Req> Service<Req> for AlwaysFails {
	type Response = ();
	type Error = RetryError<&'static str>;
	type Future = std::future::Ready<Result<(), RetryError<&'static str>>>;

	fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		Poll::Ready(Ok(()))
	}

	fn call(&mut self, _req: Req) -> Self::Future {
		self.calls.fetch_add(1, Ordering::SeqCst);
		// cloned per call: the future must own what it fails with
		std::future::ready(Err(self.error.clone()))
	}
}

/// Sends `requests` copies of `request` at once through the real production stack, on a budget
/// that grants nothing at all, every send failing with a lost transport: how many sends each
/// made.
async fn sends_of_requests_failing_together<Req>(request: Req, requests: usize) -> Vec<usize>
where
	Req: Replayable + Clone,
{
	let layer = RetryMapLayer::new(RetryPolicy::new(TpsBudget::new(
		Duration::from_secs(1),
		0,
		0.0,
	)));
	let calls: Vec<_> = (0..requests)
		.map(|_| Arc::new(AtomicUsize::new(0)))
		.collect();
	let results = futures::future::join_all(calls.iter().map(|calls| {
		layer
			.layer(AlwaysFails {
				calls: Arc::clone(calls),
				error: RetryError::RetryLostTransport("fetch failed"),
			})
			.oneshot(request.clone())
	}))
	.await;
	assert!(results.iter().all(|result| *result == Err("fetch failed")));
	calls
		.iter()
		.map(|calls| calls.load(Ordering::SeqCst))
		.collect()
}

/// Every chunk of many failing together keeps going for its transfer's whole budget, whatever
/// the shared budget, and spends it at the pace of the clock, not once per chunk.
#[tokio::test(start_paused = true)]
async fn every_chunk_failing_together_gets_its_whole_budget() {
	let start = tokio::time::Instant::now();
	let sends = sends_of_requests_failing_together(Chunk::new(), CONCURRENT_REQUESTS).await;
	// the timers round each pause up to the millisecond
	assert!(start.elapsed() <= TRANSFER_RETRY_BUDGET + Duration::from_secs(1));
	assert!(start.elapsed() > TRANSFER_RETRY_BUDGET - MAX_BACKOFF);
	assert!(sends.iter().all(|sends| *sends > 30), "{sends:?}");
}

/// Every other replay-safe request of many failing together is sent three times at most, with
/// no pause, whatever the budget.
#[tokio::test(start_paused = true)]
async fn every_request_of_no_transfer_failing_together_is_sent_three_times_at_most() {
	let start = tokio::time::Instant::now();
	let sends = sends_of_requests_failing_together(Read, CONCURRENT_REQUESTS).await;
	assert_eq!(start.elapsed(), Duration::ZERO);
	assert_eq!(sends, [3; CONCURRENT_REQUESTS]);
}

/// A request sent once (see [`RetryMapLayer::single_attempt`]) is not sent again for a lost
/// transport either.
#[tokio::test(start_paused = true)]
async fn a_single_attempt_is_not_retried_after_a_lost_transport() {
	let calls = Arc::new(AtomicUsize::new(0));
	let stack = RetryMapLayer::new(RetryPolicy::new(TpsBudget::default()))
		.single_attempt()
		.layer(AlwaysFails {
			calls: calls.clone(),
			error: RetryError::RetryLostTransport("fetch failed"),
		});
	assert_eq!(
		stack.clone().oneshot(Chunk::new()).await,
		Err("fetch failed")
	);
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	assert_eq!(stack.oneshot(Read).await, Err("fetch failed"));
	assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// Dropping a request's future during a pause ends it there: the request is not sent again,
/// nothing waits the pause out, and its transfer no longer counts it as waiting. This is how an
/// aborted, paused or failed transfer stops its chunks.
#[tokio::test(start_paused = true)]
async fn dropping_the_request_during_a_pause_sends_nothing_more() {
	let calls = Arc::new(AtomicUsize::new(0));
	let stack = RetryMapLayer::new(RetryPolicy::new(TpsBudget::default())).layer(AlwaysFails {
		calls: calls.clone(),
		error: RetryError::RetryLostTransport("fetch failed"),
	});
	let chunk = Chunk::new();

	let dropped = tokio::time::timeout(Duration::from_secs(20), stack.oneshot(chunk.clone())).await;
	assert!(dropped.is_err(), "the request was still pausing");
	let sent = calls.load(Ordering::SeqCst);
	assert!(sent > 1);
	assert_eq!(*chunk.0.waiting().borrow(), 0);

	tokio::time::sleep(Duration::from_secs(60)).await;
	assert_eq!(calls.load(Ordering::SeqCst), sent);
}

// ---- Reproduction of the nightly hang (deterministic, via tokio's paused clock) ----
//
// The bug never reproduced locally because it is round-trip-time dependent: the OLD code's
// ONLY stop-gate for a retryable error was `budget.withdraw()` (no per-request cap). The two
// tests below drive the REAL, unchanged `TpsBudget` with simulated RTT (tokio time is paused;
// `advance` moves the same `tokio::time::Instant` the budget reads) to show that gate's
// behavior, and the third drives the REAL production retry stack to show the staged cap fixes
// it. `TpsBudget::default()` = `new(10s, min_per_sec=10, retry_percent=0.2)`.

/// THE HANG (old code): at a high RTT the budget NEVER refuses, so the pre-fix retry loop —
/// gated solely on `budget.withdraw()` — would retry a permanent egest 404 forever. At
/// ~200ms/attempt (5 req/s, below `min_per_sec`) the `reserve` floor is never breached; 500
/// consecutive successes stand in for infinity.
#[tokio::test(start_paused = true)]
async fn budget_alone_never_refuses_at_high_rtt() {
	let budget = TpsBudget::default();
	for attempt in 0..500 {
		assert!(
			budget.withdraw(),
			"budget refused at attempt {attempt}; the pre-fix code would have stopped here, \
				 but at this RTT it never does — hence the infinite retry"
		);
		tokio::time::advance(Duration::from_millis(200)).await;
	}
}

/// WHY IT PASSED LOCALLY: at a fast RTT the budget DOES refuse within ~100 retries, so pre-fix
/// the call returned the 404 in ~2s (matching the observed 2.40s local pass). At ~10ms/attempt
/// (100 req/s, well above `min_per_sec`) withdrawals outrun the floor.
#[tokio::test(start_paused = true)]
async fn budget_alone_refuses_quickly_at_low_rtt() {
	let budget = TpsBudget::default();
	let mut granted = 0u32;
	for _ in 0..5000 {
		if !budget.withdraw() {
			break;
		}
		granted += 1;
		tokio::time::advance(Duration::from_millis(10)).await;
	}
	assert!(
		(90..=150).contains(&granted),
		"expected the budget to refuse after ~100 retries at fast RTT, got {granted}"
	);
}

/// A `tower::Service` that fails with a retryable error on every call after a simulated RTT,
/// counting calls. The safety stop lets the OLD (uncapped) code's infinite loop TERMINATE the
/// test (reaching it proves it retried far past any sane bound) instead of hanging forever.
#[derive(Clone)]
struct ForeverRetry {
	calls: Arc<AtomicUsize>,
	rtt: Duration,
	safety_stop: usize,
}

impl Service<()> for ForeverRetry {
	type Response = ();
	type Error = RetryError<&'static str>;
	type Future = Pin<Box<dyn Future<Output = Result<(), RetryError<&'static str>>> + Send>>;

	fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		Poll::Ready(Ok(()))
	}

	fn call(&mut self, _req: ()) -> Self::Future {
		let calls = self.calls.clone();
		let rtt = self.rtt;
		let safety_stop = self.safety_stop;
		Box::pin(async move {
			let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
			// Paused-clock auto-advance fires this timer with no real delay, so the budget
			// sees `rtt` elapse per attempt — i.e. a high-RTT egest.
			tokio::time::sleep(rtt).await;
			if n >= safety_stop {
				Ok(())
			} else {
				Err(RetryError::Retry("egest 404"))
			}
		})
	}
}

/// THE FIX (staged code): the real production retry stack (`RetryMapLayer` → `RetryMapService`,
/// the same wrapper `get_raw_bytes` builds) GIVES UP after `MAX_RETRIES` retries on a
/// forever-retryable error at high RTT, instead of looping until the 1000-call safety stop.
/// Run against the pre-fix code (`git stash`/worktree at HEAD) this same test instead reaches
/// `calls == 1000`, demonstrating the unbounded retry.
#[tokio::test(start_paused = true)]
async fn real_retry_stack_gives_up_after_max_retries_at_high_rtt() {
	let calls = Arc::new(AtomicUsize::new(0));
	let service = ForeverRetry {
		calls: calls.clone(),
		rtt: Duration::from_millis(200), // 5 req/s — below min_per_sec, so the budget never refuses
		safety_stop: 1000,
	};
	let stack = RetryMapLayer::new(RetryPolicy::new(TpsBudget::default())).layer(service);

	// Must RESOLVE (not hang). Pre-fix this only terminated via the safety stop.
	let result: Result<(), &str> = stack.oneshot(()).await;

	assert_eq!(
		calls.load(Ordering::SeqCst),
		(MAX_RETRIES + 1) as usize,
		"expected 1 initial attempt + MAX_RETRIES retries, then give up"
	);
	assert_eq!(
		result,
		Err("egest 404"),
		"the real last error must propagate to the caller"
	);
}

/// Fails with the pre-send connect class until its `succeed_after`th call. Unlike
/// [`ForeverRetry`] it takes no RTT: a resolver that is down answers instantly, which is the
/// whole reason this class needs a pause rather than an immediate re-attempt.
#[derive(Clone)]
struct ConnectFailsUntil {
	calls: Arc<AtomicUsize>,
	succeed_after: usize,
}

impl Service<()> for ConnectFailsUntil {
	type Response = ();
	type Error = RetryError<&'static str>;
	type Future = Pin<Box<dyn Future<Output = Result<(), RetryError<&'static str>>> + Send>>;

	fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		Poll::Ready(Ok(()))
	}

	fn call(&mut self, _req: ()) -> Self::Future {
		let calls = self.calls.clone();
		let succeed_after = self.succeed_after;
		Box::pin(async move {
			let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
			if n >= succeed_after {
				Ok(())
			} else {
				Err(RetryError::RetryAfterBackoff("dns error"))
			}
		})
	}
}

/// THE FIX, end to end: a resolver that comes back during the backoff is absorbed by the real
/// production stack and the caller never sees an error. This is the nightly case — three tests
/// panicked on an `EAI_NONAME` that had cleared long before this budget would run out — and it
/// is what classification alone does NOT buy: without the pause the retries all land inside the
/// same outage, milliseconds apart.
#[tokio::test(start_paused = true)]
async fn real_retry_stack_absorbs_a_connect_failure_that_clears() {
	let calls = Arc::new(AtomicUsize::new(0));
	let service = ConnectFailsUntil {
		calls: calls.clone(),
		succeed_after: 3,
	};
	let stack = RetryMapLayer::new(RetryPolicy::new(TpsBudget::default())).layer(service);
	let start = tokio::time::Instant::now();

	let result: Result<(), &str> = stack.oneshot(()).await;

	assert_eq!(result, Ok(()), "the caller must never see the blip");
	assert_eq!(calls.load(Ordering::SeqCst), 3);
	assert_eq!(
		start.elapsed(),
		Duration::from_millis(600),
		"two retries, paused 200ms then 400ms"
	);
}

/// The other half of the bargain: an outage that does NOT clear still surfaces, capped, so a
/// device that is simply offline pays a bounded latency instead of retrying into the void.
#[tokio::test(start_paused = true)]
async fn real_retry_stack_gives_up_on_a_persistent_connect_failure() {
	let calls = Arc::new(AtomicUsize::new(0));
	let service = ConnectFailsUntil {
		calls: calls.clone(),
		succeed_after: usize::MAX,
	};
	let stack = RetryMapLayer::new(RetryPolicy::new(TpsBudget::default())).layer(service);
	let start = tokio::time::Instant::now();

	let result: Result<(), &str> = stack.oneshot(()).await;

	assert_eq!(result, Err("dns error"), "the real error still propagates");
	assert_eq!(
		calls.load(Ordering::SeqCst),
		(MAX_CONNECT_RETRIES + 1) as usize,
		"1 initial attempt + MAX_CONNECT_RETRIES"
	);
	assert_eq!(
		start.elapsed(),
		Duration::from_millis(1400),
		"the whole latency an offline device pays before the error reaches it"
	);
}

/// Fails its first call as a connection that died after the request was written, then every
/// other as a connect that was refused.
#[derive(Clone)]
struct WrittenThenRefused {
	calls: Arc<AtomicUsize>,
}

impl Service<()> for WrittenThenRefused {
	type Response = ();
	type Error = RetryError<&'static str>;
	type Future = Pin<Box<dyn Future<Output = Result<(), RetryError<&'static str>>> + Send>>;

	fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		Poll::Ready(Ok(()))
	}

	fn call(&mut self, _req: ()) -> Self::Future {
		let first = self.calls.fetch_add(1, Ordering::SeqCst) == 0;
		Box::pin(async move {
			Err(if first {
				RetryError::Retry("connection reset")
			} else {
				RetryError::RetryAfterBackoff("connection refused")
			})
		})
	}
}

/// The caller sees only the last attempt's error; the hook under the retry layer sees each.
#[tokio::test(start_paused = true)]
async fn the_failed_attempt_hook_sees_every_attempt() {
	let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
	let hook = {
		let seen = Arc::clone(&seen);
		move |e: &&'static str| seen.lock().unwrap().push(*e)
	};
	let stack = RetryMapLayer::new(RetryPolicy::new(TpsBudget::default())).layer(
		OnFailedAttemptLayer::new(hook).layer(WrittenThenRefused {
			calls: Arc::default(),
		}),
	);

	let result: Result<(), &str> = stack.oneshot(()).await;

	assert_eq!(result, Err("connection refused"));
	assert_eq!(
		*seen.lock().unwrap(),
		[
			"connection reset",
			"connection refused",
			"connection refused",
			"connection refused",
			"connection refused"
		]
	);
}
