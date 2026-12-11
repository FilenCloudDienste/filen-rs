//! The timeouts of a request over the fetch backend (wasm), which has no connect or read timeout
//! and no keepalive: the browser gives up on a silently dead connection when it pleases, if ever,
//! so without these a chunk upload, an `upload/done` or a lock request on one could wait forever.
//!
//! What fetch lets one watch decides their shape. Nothing of a request going out shows, nor any
//! sign of life before the response starts, so the wait for the response is bounded as a whole
//! ([`response_deadline`]), as the other targets' read timeout bounds the time to its first byte,
//! with time on top for the request body to go out. The response body arrives a read at a time, so
//! it is bounded by the gap between two reads ([`TimedBody::next_chunk`]), as the other targets'
//! read timeout bounds it once the body streams: a body that keeps arriving, however slowly, and
//! however long it takes in all, never times out.
//!
//! Both deadlines are kept on one timer, [`FetchTimer`]: a read pushes its deadline back, which
//! keeps the `setTimeout` already set (see the web `Sleep::reset`), where a timeout per read would
//! set and clear one each, a JS call and a closure apiece, for every read of every body. A kept
//! timeout sets another for the rest when it fires, so a request answered and read within the read
//! timeout of its start sets one in all, and a longer one one more per read timeout at most.
//!
//! A deadline moved earlier sets another at once, so none is: the wait for the response is armed
//! first at the read timeout, which no response deadline is shorter than and no first read's
//! deadline is earlier than, and pushed back to the rest of the response deadline only once that
//! passes with no response. A response that comes after the read timeout, which only a request
//! with a body waits for, can set one more for a first read due before the response deadline.
//!
//! Either timeout fails the request without a retry, as a timeout does on the other targets
//! (see `tag_failed_attempt`): another attempt would wait out another timeout on what is most
//! likely the same dead path. A chunk of a transfer is the exception: it waits for its own
//! deadline ([`super::transfer::response_deadline`]) and is sent again on another host. Dropping
//! the request's future aborts its fetch, so an abort of the call works as before.
//!
//! A timer that fires long after its deadline was not polled when it was due (see
//! [`super::transfer::fired_late`]) and is armed again.

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use std::pin::{Pin, pin};
use std::time::Duration;

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use futures::{Stream, StreamExt};

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use super::{
	DEFAULT_READ_TIMEOUT,
	transfer::{MAX_REARMS, fired_late},
};
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use crate::clock::{Instant, Sleep, sleep_until};
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use crate::network::TransferNet;
use crate::{Error, ErrorKind};

/// The slowest a request body is assumed to go out, bytes per second: 16 chunk transfers, a full
/// request pool by default, sharing a 256 kbit/s link. A 1 MiB chunk upload waits up to about 13.5
/// minutes for its response at this rate.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
const REQUEST_BODY_RATE_FLOOR: u64 = 2 * 1024;

/// How long a request whose body is `body_len` bytes waits for its response to start: the read
/// timeout of the other targets, which bounds the time to the response's first byte, and the time
/// its body takes to go out at [`REQUEST_BODY_RATE_FLOOR`], since fetch shows none of it.
///
/// A link slower than the floor, or a request pool widened past 16 with
/// `ClientConfig::with_concurrency` on a link that slow, fails an upload with
/// [`FetchTimeout::NoResponse`] rather than finishing it: the cost of bounding what cannot be
/// watched.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
pub(crate) fn response_deadline(body_len: u64) -> Duration {
	DEFAULT_READ_TIMEOUT.saturating_add(Duration::from_secs(
		body_len.div_ceil(REQUEST_BODY_RATE_FLOOR),
	))
}

/// The one timer of a request over fetch: first the deadline of its response, then that of each
/// read of its body.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
pub(crate) struct FetchTimer {
	// Boxed so that the timer moves with the response through the request's stack: tokio's
	// `Sleep`, which the native unit tests run on, is not `Unpin`.
	sleep: Pin<Box<Sleep>>,
	/// The transfer the request belongs to, which hears of the time the timer found it stopped.
	net: Option<TransferNet>,
	/// How many times a late fire armed the timer again.
	rearms: u32,
}

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
impl FetchTimer {
	/// Awaits `response` for up to `deadline` (see [`response_deadline`]), and returns it with
	/// the timer that goes on to bound its body.
	pub(crate) async fn await_response<T>(
		deadline: Duration,
		net: Option<TransferNet>,
		response: impl Future<Output = T>,
	) -> Result<(T, Self), FetchTimeout> {
		let mut start = Instant::now();
		let first = DEFAULT_READ_TIMEOUT.min(deadline);
		let mut timer = Self {
			sleep: Box::pin(sleep_until(start + first)),
			net,
			rearms: 0,
		};
		let mut response = pin!(response);
		// The read timeout first, then the rest of the response deadline: each wait's deadline is
		// no earlier than the last, so the timer set for the first is kept, and a response within
		// it leaves the timer at a deadline no later than its first read's.
		let mut waits = [first, deadline].into_iter();
		while let Some(wait) = waits.next() {
			let until = start + wait;
			timer.sleep.as_mut().reset(until);
			let response = tokio::select! {
				biased;
				response = response.as_mut() => Some(response),
				() = timer.sleep.as_mut() => None,
			};
			if let Some(response) = response {
				return Ok((response, timer));
			}
			let now = Instant::now();
			if fired_late(until, now) && timer.rearm(until, now) {
				// Not polled when it was due: the whole deadline again from here.
				start = now;
				waits = [first, deadline].into_iter();
			}
		}
		Err(FetchTimeout::NoResponse(deadline))
	}

	/// Bounds the reads of `body`, the body of the response this timer was returned with.
	pub(crate) fn bound<S>(self, body: S) -> TimedBody<S> {
		TimedBody { body, timer: self }
	}

	/// Whether the timer, which fired at `now` though due at `due`, is armed again: up to
	/// [`MAX_REARMS`] times, the stopped time noted with its transfer.
	fn rearm(&mut self, due: Instant, now: Instant) -> bool {
		if self.rearms == MAX_REARMS {
			return false;
		}
		self.rearms += 1;
		if let Some(net) = &self.net {
			net.note_stopped(due, now);
		}
		true
	}
}

/// A response body whose reads are bounded by its request's [`FetchTimer`].
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
pub(crate) struct TimedBody<S> {
	body: S,
	timer: FetchTimer,
}

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
impl<S: Stream + Unpin> TimedBody<S> {
	/// The next read of the body, which fails once [`DEFAULT_READ_TIMEOUT`] passes without one.
	pub(crate) async fn next_chunk(&mut self) -> Result<Option<S::Item>, FetchTimeout> {
		loop {
			let until = Instant::now() + DEFAULT_READ_TIMEOUT;
			self.timer.sleep.as_mut().reset(until);
			tokio::select! {
				biased;
				read = self.body.next() => return Ok(read),
				() = self.timer.sleep.as_mut() => {
					let now = Instant::now();
					if !fired_late(until, now) || !self.timer.rearm(until, now) {
						return Err(FetchTimeout::BodyStalled(DEFAULT_READ_TIMEOUT));
					}
				}
			}
		}
	}
}

/// A response over fetch, with the timer that bounds the reads of its body.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) struct TimedResponse {
	response: reqwest::Response,
	timer: FetchTimer,
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
impl TimedResponse {
	pub(crate) fn new(response: reqwest::Response, timer: FetchTimer) -> Self {
		Self { response, timer }
	}

	pub(crate) fn headers(&self) -> &reqwest::header::HeaderMap {
		self.response.headers()
	}

	pub(crate) fn url(&self) -> &reqwest::Url {
		self.response.url()
	}

	/// The response's body, a read at a time, each bounded by the request's timer.
	pub(crate) fn bytes_stream(
		self,
	) -> TimedBody<impl Stream<Item = reqwest::Result<bytes::Bytes>> + Unpin> {
		self.timer.bound(self.response.bytes_stream())
	}
}

/// A request over fetch that timed out.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum FetchTimeout {
	/// Its response did not start within its [`response_deadline`].
	#[error("no response within {0:?}")]
	NoResponse(Duration),
	/// Its response body sent nothing for this long.
	#[error("the response body sent nothing for {0:?}")]
	BodyStalled(Duration),
}

// the kind a timeout of the other targets' transport has
impl From<FetchTimeout> for Error {
	fn from(e: FetchTimeout) -> Self {
		Error::custom_with_source(ErrorKind::Reqwest, e, None::<&'static str>)
	}
}

#[cfg(test)]
mod tests {
	use futures::stream;

	use super::*;
	use crate::consts::FULL_CHUNK_BYTES;

	#[test]
	fn a_request_without_a_body_waits_the_read_timeout_for_its_response() {
		assert_eq!(response_deadline(0), Duration::from_secs(300));
	}

	#[test]
	fn a_chunk_upload_waits_for_its_response_as_long_as_its_body_takes_at_the_floor() {
		let chunk = u64::try_from(FULL_CHUNK_BYTES).unwrap();
		// 300 s, and 1_048_604 bytes at 2 KiB/s
		assert_eq!(response_deadline(chunk), Duration::from_secs(300 + 513));
	}

	#[test]
	fn a_response_deadline_for_the_largest_body_does_not_overflow() {
		assert_eq!(
			response_deadline(u64::MAX),
			Duration::from_secs(300 + u64::MAX.div_ceil(2048))
		);
	}

	/// A body of `reads` that come `gap` apart, then end.
	fn body_arriving_every(gap: Duration, reads: u8) -> impl Stream<Item = u8> + Unpin {
		Box::pin(stream::unfold(0u8, move |sent| async move {
			(sent < reads).then_some(())?;
			tokio::time::sleep(gap).await;
			Some((sent, sent + 1))
		}))
	}

	#[tokio::test(start_paused = true)]
	async fn a_response_that_starts_within_its_deadline_is_awaited() {
		let started = FetchTimer::await_response(response_deadline(0), None, async {
			tokio::time::sleep(Duration::from_secs(299)).await;
			7
		})
		.await
		.map(|(response, _)| response);
		assert_eq!(started, Ok(7));
	}

	#[tokio::test(start_paused = true)]
	async fn a_response_that_does_not_start_within_its_deadline_times_out() {
		let begin = Instant::now();
		let started =
			FetchTimer::await_response(response_deadline(0), None, std::future::pending::<()>())
				.await
				.map(|(response, _)| response);
		assert_eq!(
			started,
			Err(FetchTimeout::NoResponse(Duration::from_secs(300)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(300));
	}

	#[tokio::test(start_paused = true)]
	async fn a_chunk_upload_waits_for_its_response_past_the_read_timeout() {
		let chunk = u64::try_from(FULL_CHUNK_BYTES).unwrap();
		let started = FetchTimer::await_response(response_deadline(chunk), None, async {
			tokio::time::sleep(Duration::from_secs(812)).await;
			7
		})
		.await
		.map(|(response, _)| response);
		assert_eq!(started, Ok(7));
	}

	#[tokio::test(start_paused = true)]
	async fn a_body_that_keeps_arriving_never_times_out_however_long_it_takes() {
		let ((), timer) = FetchTimer::await_response(response_deadline(0), None, async {})
			.await
			.unwrap();
		// a read every 299 s, 1495 s in all: five times the read timeout
		let mut body = timer.bound(body_arriving_every(Duration::from_secs(299), 5));
		let mut reads = Vec::new();
		while let Some(read) = body.next_chunk().await.unwrap() {
			reads.push(read);
		}
		assert_eq!(reads, [0, 1, 2, 3, 4]);
	}

	#[tokio::test(start_paused = true)]
	async fn a_body_that_sends_nothing_for_the_read_timeout_times_out() {
		let ((), timer) = FetchTimer::await_response(response_deadline(0), None, async {})
			.await
			.unwrap();
		let mut body = timer.bound(stream::iter([1u8]).chain(stream::pending()));
		assert_eq!(body.next_chunk().await, Ok(Some(1)));
		let stalled = Instant::now();
		assert_eq!(
			body.next_chunk().await,
			Err(FetchTimeout::BodyStalled(Duration::from_secs(300)))
		);
		assert_eq!(stalled.elapsed(), Duration::from_secs(300));
	}

	#[tokio::test(start_paused = true)]
	async fn the_first_read_of_a_late_response_gets_the_whole_read_timeout() {
		// The response comes a second before its deadline, and the first read a second before
		// the read timeout after that, past what was left of the response's deadline.
		let ((), timer) = FetchTimer::await_response(response_deadline(0), None, async {
			tokio::time::sleep(Duration::from_secs(299)).await;
		})
		.await
		.unwrap();
		let mut body = timer.bound(body_arriving_every(Duration::from_secs(299), 1));
		assert_eq!(body.next_chunk().await, Ok(Some(0)));
		assert_eq!(body.next_chunk().await, Ok(None));
	}

	#[tokio::test(start_paused = true)]
	async fn a_body_stalled_after_an_upload_times_out_at_the_read_timeout_not_the_upload_deadline()
	{
		// The response deadline of a chunk upload is 813 s; its body's first read gets 300 s.
		let chunk = u64::try_from(FULL_CHUNK_BYTES).unwrap();
		let ((), timer) = FetchTimer::await_response(response_deadline(chunk), None, async {})
			.await
			.unwrap();
		let mut body = timer.bound(stream::pending::<u8>());
		let begin = Instant::now();
		assert_eq!(
			body.next_chunk().await,
			Err(FetchTimeout::BodyStalled(Duration::from_secs(300)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(300));
	}

	/// How long a request whose body is `body_len` bytes waits, from its start, for a response
	/// that never comes.
	async fn no_response_after(body_len: u64) -> Duration {
		let begin = Instant::now();
		let started = FetchTimer::await_response(
			response_deadline(body_len),
			None,
			std::future::pending::<()>(),
		)
		.await
		.map(|(response, _)| response);
		assert_eq!(
			started,
			Err(FetchTimeout::NoResponse(response_deadline(body_len)))
		);
		begin.elapsed()
	}

	#[tokio::test(start_paused = true)]
	async fn a_request_with_a_byte_of_body_gets_no_response_a_second_after_the_read_timeout() {
		assert_eq!(no_response_after(1).await, Duration::from_secs(301));
	}

	#[tokio::test(start_paused = true)]
	async fn a_body_a_byte_past_a_floor_second_waits_another_second_for_its_response() {
		assert_eq!(no_response_after(2048).await, Duration::from_secs(301));
		assert_eq!(no_response_after(2049).await, Duration::from_secs(302));
	}

	#[tokio::test(start_paused = true)]
	async fn a_chunk_upload_gets_no_response_after_its_whole_deadline() {
		let chunk = u64::try_from(FULL_CHUNK_BYTES).unwrap();
		assert_eq!(no_response_after(chunk).await, Duration::from_secs(813));
	}

	#[tokio::test(start_paused = true)]
	async fn a_response_past_the_read_timeout_within_its_deadline_is_awaited() {
		let started = FetchTimer::await_response(response_deadline(1), None, async {
			tokio::time::sleep(Duration::from_millis(300_999)).await;
			7
		})
		.await
		.map(|(response, _)| response);
		assert_eq!(started, Ok(7));
	}

	#[tokio::test(start_paused = true)]
	async fn a_prompt_response_leaves_the_timer_at_the_read_timeout_from_the_start() {
		// Not at the 301 s the body's response deadline gives: its first read's deadline, a read
		// timeout after the response, would then come earlier and set a second timer.
		let begin = Instant::now();
		let ((), timer) = FetchTimer::await_response(response_deadline(1), None, async {
			tokio::time::sleep(Duration::from_millis(500)).await;
		})
		.await
		.unwrap();
		assert_eq!(timer.sleep.deadline(), begin + Duration::from_secs(300));
	}

	#[tokio::test(start_paused = true)]
	async fn the_first_read_after_a_prompt_response_to_a_body_gets_the_read_timeout() {
		// Response deadline 301 s, response at 0.5 s: the first read is due at 300.5 s.
		let begin = Instant::now();
		let ((), timer) = FetchTimer::await_response(response_deadline(1), None, async {
			tokio::time::sleep(Duration::from_millis(500)).await;
		})
		.await
		.unwrap();
		let mut body = timer.bound(stream::pending::<u8>());
		assert_eq!(
			body.next_chunk().await,
			Err(FetchTimeout::BodyStalled(Duration::from_secs(300)))
		);
		assert_eq!(begin.elapsed(), Duration::from_millis(300_500));
	}

	#[tokio::test(start_paused = true)]
	async fn the_first_read_after_a_late_upload_response_is_due_before_the_response_deadline() {
		// Response deadline 813 s, response at 500 s: the first read is due at 800 s.
		let chunk = u64::try_from(FULL_CHUNK_BYTES).unwrap();
		let begin = Instant::now();
		let ((), timer) = FetchTimer::await_response(response_deadline(chunk), None, async {
			tokio::time::sleep(Duration::from_secs(500)).await;
		})
		.await
		.unwrap();
		let mut body = timer.bound(stream::pending::<u8>());
		assert_eq!(
			body.next_chunk().await,
			Err(FetchTimeout::BodyStalled(Duration::from_secs(300)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(800));
	}

	#[tokio::test(start_paused = true)]
	async fn a_body_that_stalls_after_a_late_read_times_out_a_read_timeout_after_it() {
		// A read at 299 s after a response at 0 s, then nothing: due at 599 s, not at 300 s.
		let begin = Instant::now();
		let ((), timer) = FetchTimer::await_response(response_deadline(1), None, async {})
			.await
			.unwrap();
		let mut body =
			timer.bound(body_arriving_every(Duration::from_secs(299), 1).chain(stream::pending()));
		assert_eq!(body.next_chunk().await, Ok(Some(0)));
		assert_eq!(
			body.next_chunk().await,
			Err(FetchTimeout::BodyStalled(Duration::from_secs(300)))
		);
		assert_eq!(begin.elapsed(), Duration::from_secs(599));
	}

	#[test]
	fn a_fetch_timeout_is_a_transport_error() {
		let error = Error::from(FetchTimeout::BodyStalled(Duration::from_secs(300)));
		assert_eq!(error.kind(), ErrorKind::Reqwest);
		assert_eq!(
			error.downcast_ref::<FetchTimeout>(),
			Some(&FetchTimeout::BodyStalled(Duration::from_secs(300)))
		);
	}
}
