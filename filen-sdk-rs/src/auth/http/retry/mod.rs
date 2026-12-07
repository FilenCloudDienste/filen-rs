use std::{
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
	time::Duration,
};

use futures::future::{self, Either, Map};
use tower::{
	Layer, Service,
	retry::{Policy, Retry, RetryLayer},
};

use super::tower_wasm_time::tps_budget::TpsBudget;
use crate::clock::{Sleep, sleep};

/// Hard per-request ceiling on retries, independent of the [`TpsBudget`].
///
/// The budget only throttles the aggregate retry *rate*: its `sum()` always includes a constant
/// `reserve` floor, so a single request that keeps failing with a retryable error never drives the
/// budget to zero once its retry rate falls to ~`min_per_sec` — at a high enough round-trip time it
/// would retry **forever**. (That is exactly how the nightly egest-download test hung on a
/// permanently-missing chunk.) This cap bounds any one request to a finite number of attempts
/// regardless of the budget. Each request session gets a fresh count because tower clones the
/// `Policy` per request (the shared budget lives behind an `Arc`, so only the rate state is shared).
const MAX_RETRIES: u32 = 10;

/// Per-request ceiling on retries of a *pre-send connect* failure — the class that pauses before
/// re-attempting (see [`RetryError::RetryAfterBackoff`]). It is separate from [`MAX_RETRIES`], and
/// much smaller, because these retries cost wall-clock time: a device that is genuinely offline
/// answers every lookup instantly, so this cap times [`CONNECT_BACKOFF_BASE`] is the latency such a
/// device pays before the error reaches the caller. Only a transfer's request waits out the
/// transport schedule after it ([`Replayable::outlasts_an_outage`]).
const MAX_CONNECT_RETRIES: u32 = 3;

/// Pause before the first re-attempt of a pre-send connect failure, doubled per attempt: the
/// schedule is 200ms, 400ms, 800ms, so the class rides out a resolver outage of ~1.4s and no more.
/// A longer outage still surfaces as an error, exactly as it does today; widen this only with
/// evidence that real outages sit above it, since every millisecond added here is latency an
/// offline device pays on every single request.
const CONNECT_BACKOFF_BASE: Duration = Duration::from_millis(200);

/// Per-request ceiling on the paced retries of a transfer's request while the network is away
/// (see [`RetryPolicy::after_transport_backoff`]). Separate from [`MAX_CONNECT_RETRIES`], and
/// larger, because the outages it covers last longer than a resolver blip and the request it
/// saves is one chunk of a transfer of thousands: giving up fails the whole transfer. With
/// [`TRANSPORT_BACKOFF_BASE`] it is these retries' only bound: unlike the other two classes they
/// take nothing from the [`TpsBudget`].
const MAX_TRANSPORT_RETRIES: u32 = 5;

/// Pause before the first of those retries, doubled per attempt: the schedule is 1s, 2s, 4s, 8s,
/// 16s ([`transport_pauses`]). A connection closed under the request is replaced by the first
/// pause; a Wi-Fi roam, a VPN reconnect or a wake from sleep takes seconds to tens of seconds,
/// which the later ones cover. Over fetch, where every attempt is rejected at once, a transfer's
/// request rides out 31s in six sends. Natively, where a connect fails first, the connect
/// class's pauses come before these: 1.4s and 31s, nine sends. Either sum is also what a device
/// that is simply offline waits before a transfer fails.
const TRANSPORT_BACKOFF_BASE: Duration = Duration::from_secs(1);

/// Per-request ceiling on the instant retries of a lost transport under a request that is no
/// part of a transfer (see [`RetryError::RetryLostTransport`]). One replaces a connection closed
/// under the request. A network that is away fails them all at once, so they are few, and
/// uncharged: every request in flight then fails together, and charged they would empty the
/// shared budget for the requests that follow.
const MAX_LOST_TRANSPORT_RETRIES: u32 = 2;

/// The pauses of the transport schedule, in order.
pub(crate) fn transport_pauses() -> impl Iterator<Item = Duration> {
	(0..MAX_TRANSPORT_RETRIES).map(|attempt| TRANSPORT_BACKOFF_BASE * (1 << attempt))
}

/// A request that knows whether it can be sent a second time: whether a repeat of it changes
/// nothing more and is answered as the first was. The retry policy asks it only once an attempt
/// has failed in a way that leaves open whether the request was processed.
pub(crate) trait Replayable {
	fn is_replay_safe(&self) -> bool;

	/// Whether the request, a replay-safe one, is also worth waiting for while the network is
	/// away: a chunk of a transfer, whose failure throws away the work of every chunk before
	/// it. Any other request is given the instant and the connect class's retries only, so that
	/// a device without a network hears so promptly.
	fn outlasts_an_outage(&self) -> bool;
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
	/// Paced transport retries left, counted separately for the same reason. Cloned per request
	/// like `retries_remaining`.
	transport_retries_remaining: u32,
	/// Instant retries of a lost transport left ([`MAX_LOST_TRANSPORT_RETRIES`]). Cloned per
	/// request like `retries_remaining`.
	lost_transport_retries_remaining: u32,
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
			transport_retries_remaining: MAX_TRANSPORT_RETRIES,
			lost_transport_retries_remaining: MAX_LOST_TRANSPORT_RETRIES,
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
			Some(Either::Left(future::ready(())))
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
			Some(Either::Right(sleep(CONNECT_BACKOFF_BASE * (1 << attempt))))
		} else {
			None
		}
	}

	/// A retry after the transport schedule's next pause, for a transfer's request. The cap alone
	/// gates it. A network that goes away fails every request in flight at once, and a transfer's
	/// are many: charged to the shared budget they would empty it within the first pauses, for
	/// themselves and for every other request's retries. The pauses already keep the retries
	/// apart.
	fn after_transport_backoff(&mut self) -> Option<RetryDelay> {
		let spent = MAX_TRANSPORT_RETRIES - self.transport_retries_remaining;
		let pause = transport_pauses().nth(usize::try_from(spent).ok()?)?;
		self.transport_retries_remaining -= 1;
		Some(Either::Right(sleep(pause)))
	}

	/// An instant retry of a lost transport, for a replay-safe request that is no part of a
	/// transfer. Its own small cap alone gates it (see [`MAX_LOST_TRANSPORT_RETRIES`]).
	fn at_once_after_lost_transport(&mut self) -> Option<RetryDelay> {
		self.lost_transport_retries_remaining =
			self.lost_transport_retries_remaining.checked_sub(1)?;
		Some(Either::Left(future::ready(())))
	}
}

/// `Left` retries immediately, `Right` after a pause. Naming both branches keeps the delay off
/// the hot path: an instant retry still resolves without touching a timer.
type RetryDelay = Either<future::Ready<()>, Sleep>;

/// How the retry layer treats a failed attempt. An attempt's own layers tag it by what the
/// failure says about the request having reached the server; whether the request can be sent a
/// second time is the policy's to ask ([`Replayable`]), so that it is asked of failed requests
/// only.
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
	/// A transfer's request ([`Replayable::outlasts_an_outage`]) goes on, once that cap is spent,
	/// on the transport schedule: nothing connects while the network is away.
	RetryAfterBackoff(E),
	/// A lost transport: the attempt failed with no word on whether the request was sent, as a
	/// rejected `fetch()` does, or the network went away under a request already written.
	/// Retried only when the request can be sent a second time. The network may be what is gone,
	/// so a transfer's request ([`Replayable::outlasts_an_outage`]) is retried on the transport
	/// schedule ([`MAX_TRANSPORT_RETRIES`], [`TRANSPORT_BACKOFF_BASE`]). Any other is retried at
	/// once and only [`MAX_LOST_TRANSPORT_RETRIES`] times, which a connection closed under it
	/// needs and a device without a network fails promptly on.
	RetryLostTransport(E),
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
		| RetryError::NoRetry(e)) = self;
		e
	}

	/// The error, however it was tagged.
	fn inner(&self) -> &E {
		let (RetryError::Retry(e)
		| RetryError::RetryIfReplaySafe(e)
		| RetryError::RetryAfterBackoff(e)
		| RetryError::RetryLostTransport(e)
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

	/// This layer without retries: one attempt, its error mapped as any other's. The shared
	/// budget is still credited for a success.
	pub(crate) fn single_attempt(&self) -> Self {
		Self {
			policy: RetryPolicy {
				retries_remaining: 0,
				connect_retries_remaining: 0,
				transport_retries_remaining: 0,
				lost_transport_retries_remaining: 0,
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
	E: std::fmt::Debug,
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
	E: std::fmt::Debug,
	Req: Clone + Replayable,
{
	type Future = RetryDelay;

	fn retry(
		&mut self,
		req: &mut Req,
		result: &mut Result<Res, RetryError<E>>,
	) -> Option<Self::Future> {
		match result {
			Ok(_) => {
				self.budget.deposit();
				None
			}
			Err(RetryError::Retry(_)) => self.at_once(),
			Err(RetryError::RetryIfReplaySafe(_)) => {
				if self.can_replay(req) {
					self.at_once()
				} else {
					None
				}
			}
			Err(RetryError::RetryAfterBackoff(_)) => {
				// The connect class first, for every request, as nothing was sent. Once it is
				// spent, or the budget refuses it, the network is away for longer than a blip.
				match self.after_connect_backoff() {
					Some(delay) => Some(delay),
					None if req.outlasts_an_outage() => self.after_transport_backoff(),
					None => None,
				}
			}
			Err(RetryError::RetryLostTransport(_)) => {
				if !self.can_replay(req) {
					None
				} else if req.outlasts_an_outage() {
					self.after_transport_backoff()
				} else {
					self.at_once_after_lost_transport()
				}
			}
			Err(RetryError::NoRetry(_)) => None,
		}
	}

	fn clone_request(&mut self, req: &Req) -> Option<Req> {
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
