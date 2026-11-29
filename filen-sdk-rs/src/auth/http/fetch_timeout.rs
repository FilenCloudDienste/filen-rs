//! The timeouts of a request over the fetch backend (wasm), which has no connect or read timeout
//! and no keepalive: the browser gives up on a silently dead connection when it pleases, if ever,
//! so without these a chunk upload, an `upload/done` or a lock request on one could wait forever.
//!
//! What fetch lets one watch decides their shape. Nothing of a request going out shows, nor any
//! sign of life before the response starts, so the wait for the response is bounded as a whole
//! ([`response_deadline`]), as the other targets' read timeout bounds the time to its first byte,
//! with time on top for the request body to go out. The response body arrives a read at a time, so
//! it is bounded by the gap between two reads ([`next_body_chunk`]), as the other targets' read
//! timeout bounds it once the body streams: a body that keeps arriving, however slowly, and however
//! long it takes in all, never times out.
//!
//! Either timeout fails the request without a retry, as a timeout does on the other targets
//! (see `is_attempt_retryable`): another attempt would wait out another timeout on what is most
//! likely the same dead path. Dropping the request's future aborts its fetch, so an abort of the
//! call works as before.

use std::time::Duration;

use futures::{Stream, StreamExt};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use tokio::time::timeout;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasmtimer::tokio::timeout;

use super::DEFAULT_READ_TIMEOUT;
use crate::{Error, ErrorKind};

/// The slowest a request body is assumed to go out, bytes per second: 16 chunk transfers, a full
/// request pool by default, sharing a 256 kbit/s link. A 1 MiB chunk upload waits up to about 13.5
/// minutes for its response at this rate.
const REQUEST_BODY_RATE_FLOOR: u64 = 2 * 1024;

/// How long a request whose body is `body_len` bytes waits for its response to start: the read
/// timeout of the other targets, which bounds the time to the response's first byte, and the time
/// its body takes to go out at [`REQUEST_BODY_RATE_FLOOR`], since fetch shows none of it.
///
/// A link slower than the floor, or a request pool widened past 16 with
/// `ClientConfig::with_concurrency` on a link that slow, fails an upload with
/// [`FetchTimeout::NoResponse`] rather than finishing it: the cost of bounding what cannot be
/// watched.
pub(crate) fn response_deadline(body_len: u64) -> Duration {
	DEFAULT_READ_TIMEOUT.saturating_add(Duration::from_secs(
		body_len.div_ceil(REQUEST_BODY_RATE_FLOOR),
	))
}

/// Awaits `response`, a request whose body is `body_len` bytes, for up to its
/// [`response_deadline`].
pub(crate) async fn within_response_deadline<T>(
	body_len: u64,
	response: impl Future<Output = T>,
) -> Result<T, FetchTimeout> {
	let deadline = response_deadline(body_len);
	timeout(deadline, response)
		.await
		.map_err(|_| FetchTimeout::NoResponse(deadline))
}

/// The next read of a response body, which fails once [`DEFAULT_READ_TIMEOUT`] passes without one.
pub(crate) async fn next_body_chunk<S: Stream + Unpin>(
	body: &mut S,
) -> Result<Option<S::Item>, FetchTimeout> {
	timeout(DEFAULT_READ_TIMEOUT, body.next())
		.await
		.map_err(|_| FetchTimeout::BodyStalled(DEFAULT_READ_TIMEOUT))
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

	#[tokio::test(start_paused = true)]
	async fn a_response_that_starts_within_its_deadline_is_awaited() {
		let started = within_response_deadline(0, async {
			tokio::time::sleep(Duration::from_secs(299)).await;
			7
		})
		.await;
		assert_eq!(started, Ok(7));
	}

	#[tokio::test(start_paused = true)]
	async fn a_response_that_does_not_start_within_its_deadline_times_out() {
		let started = within_response_deadline(0, std::future::pending::<()>()).await;
		assert_eq!(
			started,
			Err(FetchTimeout::NoResponse(Duration::from_secs(300)))
		);
	}

	#[tokio::test(start_paused = true)]
	async fn a_body_that_keeps_arriving_never_times_out_however_long_it_takes() {
		// a read every 299 s, 1495 s in all: five times the read timeout
		let mut body = Box::pin(stream::unfold(0u8, |sent| async move {
			(sent < 5).then_some(())?;
			tokio::time::sleep(Duration::from_secs(299)).await;
			Some((sent, sent + 1))
		}));
		let mut reads = Vec::new();
		while let Some(read) = next_body_chunk(&mut body).await.unwrap() {
			reads.push(read);
		}
		assert_eq!(reads, [0, 1, 2, 3, 4]);
	}

	#[tokio::test(start_paused = true)]
	async fn a_body_that_sends_nothing_for_the_read_timeout_times_out() {
		let mut body = Box::pin(stream::iter([1u8]).chain(stream::pending()));
		assert_eq!(next_body_chunk(&mut body).await, Ok(Some(1)));
		assert_eq!(
			next_body_chunk(&mut body).await,
			Err(FetchTimeout::BodyStalled(Duration::from_secs(300)))
		);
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
