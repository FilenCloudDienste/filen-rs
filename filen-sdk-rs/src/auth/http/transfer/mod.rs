//! The timeouts and the reconnect rule of a transfer's requests (see `crate::network`).
//!
//! A chunk transfer waits for its response to start for [`response_deadline`]: a base, and time
//! for its body to go out with every transfer place sharing a slow link, or the upload limit when
//! that is slower. A body that stops arriving times out after the read timeout as any other. A
//! transfer's timeout is sent again on another host (`RetryError::RetryIfTransfer`). Natively a
//! transfer goes out on a client without reqwest's read timeout, which counts from the request's
//! start and so would cut a slow upload short; the timers here take its place, as
//! `fetch_timeout`'s do over fetch.
//!
//! A timer that fires long after its deadline was not polled when it was due: its transfer was
//! paused by the host (or, on the web, whose clock runs on, the device slept; a native clock does
//! not). It is armed again, up to [`MAX_REARMS`] times, rather than failing the request, and the
//! time it missed is charged to no budget (`TransferNet::note_stopped`).
//!
//! A transfer's request still waiting for its response when the network returns from an outage
//! is ended for another attempt (`network::returned`): it may sit on a connection that died with
//! the network. One whose response has started is left to its body's timer.

use std::{
	pin::Pin,
	task::{Context, Poll},
	time::Duration,
};

use tower::{Layer, Service};

use super::retry::Replayable;
use crate::{
	clock::Instant,
	network::{self, RequestGuard, TransferNet},
};

/// The least a transfer's request waits for its response to start.
const RESPONSE_DEADLINE_BASE: Duration = Duration::from_secs(120);

/// The slowest a transfer's request body is assumed to go out, bytes per second, shared by every
/// transfer place: 200 kbit/s.
const TRANSFER_BODY_RATE_FLOOR: u64 = 25_600;

/// How much later than its deadline a timer may fire and still be on time: later, its request was
/// not polled when it was due.
pub(crate) const LATE_FIRE: Duration = Duration::from_secs(10);

/// How many times a timer that fired late is armed again before it times out after all: a request
/// stopped that often is better sent again.
pub(crate) const MAX_REARMS: u32 = 16;

/// The rate a transfer's request body is assumed to go out at, bytes per second, shared by every
/// transfer place: the floor, or the upload limit (`upload_limit`, bytes per second) below it.
pub(crate) fn body_rate(upload_limit: Option<u64>) -> u64 {
	upload_limit.map_or(TRANSFER_BODY_RATE_FLOOR, |limit| {
		limit.clamp(1, TRANSFER_BODY_RATE_FLOOR)
	})
}

/// How long a transfer's request with a body of `body_len` bytes waits for its response to start,
/// with `transfers` transfer places sharing a link that sends `rate` bytes per second.
pub(crate) fn response_deadline(body_len: u64, transfers: usize, rate: u64) -> Duration {
	let transfers = u64::try_from(transfers).unwrap_or(u64::MAX).max(1);
	RESPONSE_DEADLINE_BASE.saturating_add(Duration::from_secs(
		body_len.saturating_mul(transfers).div_ceil(rate.max(1)),
	))
}

/// Whether a timer due at `deadline` that fired `now` fired so late that its request was stopped
/// meanwhile (see [`LATE_FIRE`]).
pub(crate) fn fired_late(deadline: Instant, now: Instant) -> bool {
	now.saturating_duration_since(deadline) > LATE_FIRE
}

/// How an attempt waits for its response.
#[derive(Clone, Debug)]
pub(crate) enum Timing {
	/// As any request: the client's read timeout natively, `fetch_timeout`'s over fetch.
	Standard,
	/// A chunk of `net`: its response is due within `response`, and natively its body may go
	/// quiet for `body_idle` at most (over fetch, as any other's).
	Transfer {
		response: Duration,
		net: TransferNet,
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		body_idle: Option<Duration>,
	},
}

/// A request of a transfer still waiting for its response when the network returned from an
/// outage (see `network::returned`).
#[derive(Debug, thiserror::Error)]
#[error("the network came back while the request waited for its response")]
pub(crate) struct NetworkReturned;

/// `fut`, a transfer's request waiting for its response, unless the network returns from an
/// outage first.
pub(crate) async fn unless_returned<T>(fut: impl Future<Output = T>) -> Result<T, NetworkReturned> {
	let returned = network::returned();
	tokio::select! {
		biased;
		output = fut => Ok(output),
		() = returned => {
			tracing::info!("the network came back; sending the transfer's request again");
			Err(NetworkReturned)
		}
	}
}

/// Counts each request of a transfer as in flight with its transfer for as long as it lives, its
/// waits included (see `TransferNet::request`). Sits above the retry layer.
#[derive(Clone, Copy, Default)]
pub(crate) struct CountRequestsLayer;

impl<S> Layer<S> for CountRequestsLayer {
	type Service = CountRequests<S>;

	fn layer(&self, inner: S) -> Self::Service {
		CountRequests { inner }
	}
}

/// See [`CountRequestsLayer`].
#[derive(Clone)]
pub(crate) struct CountRequests<S> {
	inner: S,
}

impl<S, Req> Service<Req> for CountRequests<S>
where
	S: Service<Req>,
	Req: Replayable,
{
	type Response = S::Response;
	type Error = S::Error;
	type Future = Counted<S::Future>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, req: Req) -> Self::Future {
		let guard = req.transfer().map(TransferNet::request);
		Counted {
			inner: self.inner.call(req),
			_guard: guard,
		}
	}
}

#[pin_project::pin_project]
pub(crate) struct Counted<F> {
	#[pin]
	inner: F,
	_guard: Option<RequestGuard>,
}

impl<F: Future> Future for Counted<F> {
	type Output = F::Output;

	fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
		self.project().inner.poll(cx)
	}
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use native::*;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod native {
	use std::{
		pin::{Pin, pin},
		task::{Context, Poll},
		time::Duration,
	};

	use bytes::Bytes;
	use http_body::{Body, Frame, SizeHint};
	use reqwest::ResponseBuilderExt;

	use super::{MAX_REARMS, fired_late};
	use crate::{
		auth::http::fetch_timeout::FetchTimeout,
		clock::{Instant, Sleep, sleep_until},
		network::TransferNet,
	};

	/// Awaits `response`, a request of `net`, for up to `deadline`, armed again after a late fire
	/// (see [`fired_late`]).
	pub(crate) async fn await_response<T>(
		deadline: Duration,
		net: &TransferNet,
		response: impl Future<Output = T>,
	) -> Result<T, FetchTimeout> {
		let mut until = Instant::now() + deadline;
		let mut timer = pin!(sleep_until(until));
		let mut response = pin!(response);
		let mut rearms = 0;
		loop {
			tokio::select! {
				biased;
				response = response.as_mut() => return Ok(response),
				() = timer.as_mut() => {
					let now = Instant::now();
					if !fired_late(until, now) || rearms == MAX_REARMS {
						return Err(FetchTimeout::NoResponse(deadline));
					}
					net.note_stopped(until, now);
					rearms += 1;
					until = now + deadline;
					timer.as_mut().reset(until);
				}
			}
		}
	}

	/// `response`, of a request of `net`, with a body that fails once it sends nothing for
	/// `idle`.
	pub(crate) fn bound_body(
		response: reqwest::Response,
		idle: Duration,
		net: TransferNet,
	) -> reqwest::Response {
		let url = response.url().clone();
		let (mut parts, body) = http::Response::<reqwest::Body>::from(response).into_parts();
		// The URL is what a failed read of the body names (see `download_body`), and the only way
		// to set it again is the builder's.
		if let Ok(with_url) = http::Response::builder().url(url).body(()) {
			parts.extensions.extend(with_url.into_parts().0.extensions);
		}
		let body = reqwest::Body::wrap(IdleBody::new(body, idle, net));
		reqwest::Response::from(http::Response::from_parts(parts, body))
	}

	/// A response body that fails with a timeout once it sends nothing for `idle`. The timer is
	/// moved only when it fires, not on every frame.
	#[pin_project::pin_project]
	struct IdleBody {
		#[pin]
		inner: reqwest::Body,
		#[pin]
		timer: Sleep,
		idle: Duration,
		last_frame: Instant,
		rearms: u32,
		net: TransferNet,
	}

	impl IdleBody {
		fn new(inner: reqwest::Body, idle: Duration, net: TransferNet) -> Self {
			let now = Instant::now();
			Self {
				inner,
				timer: sleep_until(now + idle),
				idle,
				last_frame: now,
				rearms: 0,
				net,
			}
		}
	}

	impl Body for IdleBody {
		type Data = Bytes;
		type Error = Box<dyn std::error::Error + Send + Sync>;

		fn poll_frame(
			self: Pin<&mut Self>,
			cx: &mut Context<'_>,
		) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
			let mut this = self.project();
			if let Poll::Ready(frame) = this.inner.poll_frame(cx) {
				*this.last_frame = Instant::now();
				return Poll::Ready(frame.map(|frame| frame.map_err(Into::into)));
			}
			loop {
				if this.timer.as_mut().poll(cx).is_pending() {
					return Poll::Pending;
				}
				let now = Instant::now();
				let due = *this.last_frame + *this.idle;
				let late = fired_late(this.timer.deadline(), now);
				if now >= due && (!late || *this.rearms == MAX_REARMS) {
					return Poll::Ready(Some(Err(Box::new(std::io::Error::new(
						std::io::ErrorKind::TimedOut,
						FetchTimeout::BodyStalled(*this.idle),
					)))));
				}
				// A frame came since the timer was set, or the body was not polled when it was due.
				let next = if now >= due {
					this.net.note_stopped(this.timer.deadline(), now);
					*this.rearms += 1;
					*this.last_frame = now;
					now + *this.idle
				} else {
					due
				};
				this.timer.as_mut().reset(next);
			}
		}

		fn is_end_stream(&self) -> bool {
			self.inner.is_end_stream()
		}

		fn size_hint(&self) -> SizeHint {
			self.inner.size_hint()
		}
	}
}

#[cfg(test)]
mod tests;
