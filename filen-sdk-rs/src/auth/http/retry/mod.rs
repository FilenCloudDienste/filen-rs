use std::{
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
	time::Duration,
};

use futures::future::Map;
use tower::{
	Layer, Service,
	retry::{Policy, Retry, RetryLayer},
};

use super::tower_wasm_time::tps_budget::TpsBudget;
use crate::{
	ErrorKind,
	clock::{Sleep, sleep},
	network::{self, AttemptStart, OutageClock, TransferNet},
	util::MaybeSendBoxFuture,
};

/// Hard per-request ceiling on retries, independent of the [`TpsBudget`].
///
/// The budget only throttles the aggregate retry *rate*: its `sum()` always includes a constant
/// `reserve` floor, so a single request that keeps failing with a retryable error never drives the
/// budget to zero once its retry rate falls to ~`min_per_sec` — at a high enough round-trip time it
/// would retry **forever**. (That is exactly how the nightly egest-download test hung on a
/// permanently-missing chunk.) This cap bounds any one request to a finite number of attempts
/// regardless of the budget. Each request session gets a fresh count because tower clones the
/// `Policy` per request (the shared budget lives behind an `Arc`, so only the rate state is shared).
/// A transfer's request is bounded by its time budget instead ([`network::TRANSFER_RETRY_BUDGET`]).
const MAX_RETRIES: u32 = 10;

/// Per-request ceiling on retries of a *pre-send connect* failure — the class that pauses before
/// re-attempting (see [`RetryError::RetryAfterBackoff`]). It is separate from [`MAX_RETRIES`], and
/// much smaller, because these retries cost wall-clock time: a device that is genuinely offline
/// answers every lookup instantly, so this cap times [`CONNECT_BACKOFF_BASE`] is the latency such a
/// device pays before the error reaches the caller.
const MAX_CONNECT_RETRIES: u32 = 3;

/// Pause before the first re-attempt of a pre-send connect failure, doubled per attempt: the
/// schedule is 200ms, 400ms, 800ms, so the class rides out a resolver outage of ~1.4s and no more.
/// A longer outage still surfaces as an error, exactly as it does today; widen this only with
/// evidence that real outages sit above it, since every millisecond added here is latency an
/// offline device pays on every single request.
const CONNECT_BACKOFF_BASE: Duration = Duration::from_millis(200);

/// Per-request ceiling on the instant retries of a lost transport under a request that is no
/// part of a transfer (see [`RetryError::RetryLostTransport`]). One replaces a connection closed
/// under the request. A network that is away fails them all at once, so they are few, and
/// uncharged: every request in flight then fails together, and charged they would empty the
/// shared budget for the requests that follow.
const MAX_LOST_TRANSPORT_RETRIES: u32 = 2;

/// A request that knows whether it can be sent a second time: whether a repeat of it changes
/// nothing more and is answered as the first was. The retry policy asks it only once an attempt
/// has failed in a way that leaves open whether the request was processed.
pub(crate) trait Replayable {
	fn is_replay_safe(&self) -> bool;

	/// The transfer the request, a replay-safe one, is a chunk of. A chunk is sent again within
	/// its transfer's time budget, waiting for the network while the device is offline: its
	/// failure throws away the work of every chunk before it. Any other request is given the
	/// instant and the connect class's retries only, so that a device without a network hears so
	/// promptly.
	fn transfer(&self) -> Option<&TransferNet>;

	/// Points a chunk of a transfer at another host serving it, for its next attempt, and returns
	/// that host, if it has one to go to.
	fn rotate_host(&mut self) -> Option<&'static str>;
}

/// The kind of a failed attempt's error, for the transfer's observer.
pub(crate) trait AttemptErrorKind {
	fn attempt_error_kind(&self) -> ErrorKind;
}

impl AttemptErrorKind for crate::Error {
	fn attempt_error_kind(&self) -> ErrorKind {
		self.kind()
	}
}

#[derive(Clone, Debug)]
pub(crate) struct RetryPolicy {
	budget: Arc<TpsBudget>,
	/// Retries left for *this* request session; decremented on each retry, reset per request by
	/// tower's per-request policy clone. Not shared (unlike `budget`), so it bounds a single call.
	retries_remaining: u32,
	/// Retries left for the pre-send connect class specifically, counted separately because each
	/// one sleeps. Cloned per request like `retries_remaining`, so it too bounds a single call.
	connect_retries_remaining: u32,
	/// Instant retries of a lost transport left ([`MAX_LOST_TRANSPORT_RETRIES`]). Cloned per
	/// request like `retries_remaining`.
	lost_transport_retries_remaining: u32,
	/// Whether a chunk of a transfer is sent again at all.
	transfers: bool,
	/// When the attempt under way started: set as each attempt of a chunk is sent.
	attempt: Option<AttemptStart>,
	/// The time a chunk of a transfer spent failing, made on its first failure: per request, as
	/// tower clones the policy for each before its first failure.
	clock: OutageClock,
	/// What the request answered when a failed attempt made the policy ask whether it can be
	/// sent a second time: asked at most once per request, and never of one whose attempts all
	/// succeed.
	replayable: Option<bool>,
}

impl RetryPolicy {
	pub(crate) fn new(budget: TpsBudget) -> Self {
		Self {
			budget: Arc::new(budget),
			retries_remaining: MAX_RETRIES,
			connect_retries_remaining: MAX_CONNECT_RETRIES,
			lost_transport_retries_remaining: MAX_LOST_TRANSPORT_RETRIES,
			transfers: true,
			attempt: None,
			clock: OutageClock::default(),
			replayable: None,
		}
	}

	/// Whether `req` can be sent a second time (see [`Replayable`]).
	fn can_replay(&mut self, req: &impl Replayable) -> bool {
		*self.replayable.get_or_insert_with(|| req.is_replay_safe())
	}

	/// An instant retry, if this request and the shared budget have one left. The per-request
	/// cap comes first (it short-circuits, so an exhausted request does not also spend a shared
	/// budget token), then the rate budget. Either failing gives up and lets the real last error
	/// propagate to the caller.
	fn at_once(&mut self) -> Option<RetryDelay> {
		if self.retries_remaining > 0 && self.budget.withdraw() {
			self.retries_remaining -= 1;
			Some(RetryDelay::Now)
		} else {
			None
		}
	}

	/// A retry after the connect class's next pause. The same two gates as [`Self::at_once`],
	/// against this class's own much smaller cap: a retry that sleeps must not be handed out
	/// `MAX_RETRIES` times.
	fn after_connect_backoff(&mut self) -> Option<RetryDelay> {
		if self.connect_retries_remaining > 0 && self.budget.withdraw() {
			let attempt = MAX_CONNECT_RETRIES - self.connect_retries_remaining;
			self.connect_retries_remaining -= 1;
			Some(RetryDelay::After(sleep(
				CONNECT_BACKOFF_BASE * (1 << attempt),
			)))
		} else {
			None
		}
	}

	/// An instant retry of a lost transport, for a replay-safe request that is no part of a
	/// transfer. Its own small cap alone gates it (see [`MAX_LOST_TRANSPORT_RETRIES`]).
	fn at_once_after_lost_transport(&mut self) -> Option<RetryDelay> {
		self.lost_transport_retries_remaining =
			self.lost_transport_retries_remaining.checked_sub(1)?;
		Some(RetryDelay::Now)
	}

	/// A retry of a chunk of `net`, its attempt failed with an error of `kind`: after the pause
	/// its [`OutageClock`] grants, waiting for the network while the device is offline, on
	/// another host. `None` once its budget is spent. Nothing is charged to the shared budget: a
	/// network that goes away fails every chunk in flight at once, which would empty it for every
	/// other request, and the pauses keep the retries apart already.
	fn transfer_retry(
		&mut self,
		req: &mut impl Replayable,
		net: TransferNet,
		kind: ErrorKind,
	) -> Option<RetryDelay> {
		self.clock.attempted(self.attempt.take());
		let pause = self.clock.after_failure(&net, kind)?;
		let host = req.rotate_host();
		tracing::warn!(
			next_host = host.unwrap_or("unchanged"),
			delay_ms = u64::try_from(pause.delay.as_millis()).unwrap_or(u64::MAX),
			online = network::is_online(),
			?kind,
			"transfer request failed; sending it again",
		);
		Some(RetryDelay::Wait(Box::pin(network::wait_out(net, pause))))
	}
}

/// When a failed attempt is sent again: at once, after a pause, or once a chunk of a transfer has
/// waited out its outage. Naming the first two keeps the delay off the hot path: an instant retry
/// still resolves without touching a timer.
#[pin_project::pin_project(project = RetryDelayProj)]
pub(crate) enum RetryDelay {
	Now,
	After(#[pin] Sleep),
	Wait(MaybeSendBoxFuture<'static, ()>),
}

impl Future for RetryDelay {
	type Output = ();

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
		match self.project() {
			RetryDelayProj::Now => Poll::Ready(()),
			RetryDelayProj::After(sleep) => sleep.poll(cx),
			RetryDelayProj::Wait(wait) => wait.as_mut().poll(cx),
		}
	}
}

/// How the retry layer treats a failed attempt. An attempt's own layers tag it by what the
/// failure says about the request having reached the server; whether the request can be sent a
/// second time is the policy's to ask ([`Replayable`]), so that it is asked of failed requests
/// only. A chunk of a transfer is sent again on every tag but [`Self::NoRetry`].
#[derive(Clone, Debug)]
pub(crate) enum RetryError<E> {
	/// Retried at once, whatever the request: it provably was not processed (a pooled connection
	/// gone before the request was written, a 429), or the answer asks for it again (the
	/// gateway's `internal_error`).
	Retry(E),
	/// Retried at once, but only when the request can be sent a second time: it may have been
	/// processed, and only its answer was lost or cut short (a connection that died under the
	/// request, a 5xx or 408, a body that ended early).
	RetryIfReplaySafe(E),
	/// Retryable, but only after a pause. The transport failed before the request was sent and the
	/// cause is the local network stack rather than the peer — a resolver that briefly went away,
	/// a refused connect — so an immediate re-attempt would just re-ask the same broken resolver
	/// and burn the per-request cap in a few milliseconds. Paced by [`MAX_CONNECT_RETRIES`] and
	/// [`CONNECT_BACKOFF_BASE`] instead of the instant [`Self::Retry`] path, whatever the request.
	RetryAfterBackoff(E),
	/// A lost transport: the attempt failed with no word on whether the request was sent, as a
	/// rejected `fetch()` does, or the network went away under a request already written.
	/// Retried only when the request can be sent a second time: at once and only
	/// [`MAX_LOST_TRANSPORT_RETRIES`] times, which a connection closed under it needs and a device
	/// without a network fails promptly on.
	RetryLostTransport(E),
	/// Final for any request but a chunk of a transfer: a timeout, which another attempt of a
	/// request that is no transfer would likely wait out again on the same dead path, or a
	/// certificate the network presented in place of the server's (a captive portal).
	RetryIfTransfer(E),
	NoRetry(E),
}

impl<E> RetryError<E> {
	/// Tag `error` from whether its request, if it can be sent a second time, is worth sending
	/// again, so call sites read "classify, then tag".
	pub(crate) fn replayable_if(replayable: bool, error: E) -> Self {
		if replayable {
			RetryError::RetryIfReplaySafe(error)
		} else {
			RetryError::NoRetry(error)
		}
	}

	pub(crate) fn into_inner(self) -> E {
		let (RetryError::Retry(e)
		| RetryError::RetryIfReplaySafe(e)
		| RetryError::RetryAfterBackoff(e)
		| RetryError::RetryLostTransport(e)
		| RetryError::RetryIfTransfer(e)
		| RetryError::NoRetry(e)) = self;
		e
	}

	/// The error, however it was tagged.
	fn inner(&self) -> &E {
		let (RetryError::Retry(e)
		| RetryError::RetryIfReplaySafe(e)
		| RetryError::RetryAfterBackoff(e)
		| RetryError::RetryLostTransport(e)
		| RetryError::RetryIfTransfer(e)
		| RetryError::NoRetry(e)) = self;
		e
	}
}

#[derive(Clone)]
pub(crate) struct RetryMapLayer {
	policy: RetryPolicy,
}

impl RetryMapLayer {
	pub(crate) fn new(policy: RetryPolicy) -> Self {
		Self { policy }
	}

	/// This layer sending a chunk of a transfer again as any other request, without its budget's
	/// waits: for a test on the paused clock against a scripted server, which answers in real
	/// time while the waits pass at once.
	#[cfg(test)]
	pub(crate) fn without_transfer_waits(&self) -> Self {
		Self {
			policy: RetryPolicy {
				transfers: false,
				..self.policy.clone()
			},
		}
	}

	/// This layer without retries: one attempt, its error mapped as any other's. The shared
	/// budget is still credited for a success.
	pub(crate) fn single_attempt(&self) -> Self {
		Self {
			policy: RetryPolicy {
				retries_remaining: 0,
				connect_retries_remaining: 0,
				lost_transport_retries_remaining: 0,
				transfers: false,
				..self.policy.clone()
			},
		}
	}
}

impl<S> Layer<S> for RetryMapLayer {
	type Service = RetryMapService<S>;

	fn layer(&self, service: S) -> Self::Service {
		RetryMapService {
			inner: RetryLayer::new(self.policy.clone()).layer(service),
		}
	}
}

#[derive(Clone)]
pub(crate) struct RetryMapService<S> {
	inner: Retry<RetryPolicy, S>,
}

impl<S, Req, Res, E> Service<Req> for RetryMapService<S>
where
	S: Service<Req, Response = Res, Error = RetryError<E>> + Clone,
	Req: Clone + Replayable,
	E: std::fmt::Debug + AttemptErrorKind,
{
	type Response = Res;
	type Error = E;
	type Future = Map<
		<Retry<RetryPolicy, S> as Service<Req>>::Future,
		fn(Result<Res, RetryError<E>>) -> Result<Res, E>,
	>;

	fn poll_ready(
		&mut self,
		cx: &mut std::task::Context<'_>,
	) -> std::task::Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx).map_err(|e| e.into_inner())
	}

	fn call(&mut self, req: Req) -> Self::Future {
		futures::FutureExt::map(self.inner.call(req), |res| res.map_err(|e| e.into_inner()))
	}
}

impl<Req, Res, E> Policy<Req, Res, RetryError<E>> for RetryPolicy
where
	E: std::fmt::Debug + AttemptErrorKind,
	Req: Clone + Replayable,
{
	type Future = RetryDelay;

	fn retry(
		&mut self,
		req: &mut Req,
		result: &mut Result<Res, RetryError<E>>,
	) -> Option<Self::Future> {
		let error = match result {
			Ok(_) => {
				self.budget.deposit();
				network::note_answered();
				if let Some(net) = req.transfer() {
					net.note_answered();
				}
				return None;
			}
			Err(error) => error,
		};
		if let RetryError::NoRetry(_) = error {
			return None;
		}
		if self.transfers
			&& let Some(net) = req.transfer().cloned()
		{
			let kind = error.inner().attempt_error_kind();
			return self.transfer_retry(req, net, kind);
		}
		match error {
			RetryError::Retry(_) => self.at_once(),
			RetryError::RetryIfReplaySafe(_) => {
				if self.can_replay(req) {
					self.at_once()
				} else {
					None
				}
			}
			RetryError::RetryAfterBackoff(_) => self.after_connect_backoff(),
			RetryError::RetryLostTransport(_) => {
				if self.can_replay(req) {
					self.at_once_after_lost_transport()
				} else {
					None
				}
			}
			RetryError::RetryIfTransfer(_) | RetryError::NoRetry(_) => None,
		}
	}

	fn clone_request(&mut self, req: &Req) -> Option<Req> {
		if let Some(net) = req.transfer() {
			self.attempt = Some(net.attempt_start());
		}
		Some(req.clone())
	}
}

/// Hands the error of every failed attempt to a hook, before the retry layer it sits under decides
/// whether to send the request again. The retry layer passes on only the last attempt's error,
/// which can hide what an earlier attempt did: a request written to a connection that died before
/// its answer, then retried on a connect that failed, reaches its caller as a connect failure,
/// although the server may have processed it.
#[derive(Clone)]
pub(crate) struct OnFailedAttemptLayer<F> {
	hook: F,
}

impl<F> OnFailedAttemptLayer<F> {
	pub(crate) fn new(hook: F) -> Self {
		Self { hook }
	}
}

impl<S, F: Clone> Layer<S> for OnFailedAttemptLayer<F> {
	type Service = OnFailedAttempt<S, F>;

	fn layer(&self, inner: S) -> Self::Service {
		OnFailedAttempt {
			inner,
			hook: self.hook.clone(),
		}
	}
}

/// See [`OnFailedAttemptLayer`].
#[derive(Clone)]
pub(crate) struct OnFailedAttempt<S, F> {
	inner: S,
	hook: F,
}

impl<S, F, Req, Res, E> Service<Req> for OnFailedAttempt<S, F>
where
	S: Service<Req, Response = Res, Error = RetryError<E>>,
	F: Fn(&E) + Clone,
{
	type Response = Res;
	type Error = RetryError<E>;
	type Future = OnFailedAttemptFuture<S::Future, F>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, req: Req) -> Self::Future {
		OnFailedAttemptFuture {
			inner: self.inner.call(req),
			hook: self.hook.clone(),
		}
	}
}

#[pin_project::pin_project]
pub(crate) struct OnFailedAttemptFuture<Fut, F> {
	#[pin]
	inner: Fut,
	hook: F,
}

impl<Fut, F, Res, E> Future for OnFailedAttemptFuture<Fut, F>
where
	Fut: Future<Output = Result<Res, RetryError<E>>>,
	F: Fn(&E),
{
	type Output = Fut::Output;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		let this = self.project();
		let result = std::task::ready!(this.inner.poll(cx));
		if let Err(e) = &result {
			(this.hook)(e.inner());
		}
		Poll::Ready(result)
	}
}

#[cfg(test)]
mod tests;
