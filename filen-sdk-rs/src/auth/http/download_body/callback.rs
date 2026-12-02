use std::{
	collections::TryReserveError,
	task::{Context, Poll},
};

use crate::{Error, ErrorKind};

use super::super::{AttemptResponse, retry::RetryError};

pub(crate) struct DownloadWithCallbackLayer<'a, F: ?Sized> {
	callback: Option<&'a F>,
	max_body_len: Option<usize>,
}

impl<F: ?Sized> Clone for DownloadWithCallbackLayer<'_, F> {
	fn clone(&self) -> Self {
		Self {
			callback: self.callback,
			max_body_len: self.max_body_len,
		}
	}
}

impl<'a, F> DownloadWithCallbackLayer<'a, F>
where
	F: Fn(u64, Option<u64>) + ?Sized,
{
	pub(crate) fn new(callback: Option<&'a F>) -> Self {
		Self {
			callback,
			max_body_len: None,
		}
	}

	/// Caps the collected response body at `max_body_len` bytes, failing the request if the
	/// streamed body grows past it. Used for file-chunk downloads to bound a single chunk's buffer:
	/// without the cap a misbehaving/compromised egest node could stream a multi-GiB body for one
	/// chunk and bypass the file-IO memory budget, OOMing the client. The caller picks a bound that
	/// clears the largest legitimate chunk body across encryption versions.
	pub(crate) fn with_max_body_len(mut self, max_body_len: usize) -> Self {
		self.max_body_len = Some(max_body_len);
		self
	}
}

impl<'a, S, F: ?Sized> Layer<S> for DownloadWithCallbackLayer<'a, F> {
	type Service = DownloadWithCallbackService<'a, S, F>;

	fn layer(&self, inner: S) -> Self::Service {
		DownloadWithCallbackService {
			inner,
			callback: self.callback,
			max_body_len: self.max_body_len,
		}
	}
}

pub(crate) struct DownloadWithCallbackService<'a, S, F: ?Sized> {
	inner: S,
	callback: Option<&'a F>,
	max_body_len: Option<usize>,
}

impl<'a, S, F: ?Sized> Clone for DownloadWithCallbackService<'a, S, F>
where
	S: Clone,
{
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			callback: self.callback,
			max_body_len: self.max_body_len,
		}
	}
}

impl<'a, S, Req, F> Service<Req> for DownloadWithCallbackService<'a, S, F>
where
	S: Service<Req, Response = AttemptResponse, Error = RetryError<Error>>,
	S::Future: 'a,
	F: Fn(u64, Option<u64>) + ?Sized,
{
	type Response = Vec<u8>;
	type Error = RetryError<Error>;
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	type Future = DownloadWithCallbackFuture<'a, S::Future, F>;
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	type Future = DownloadWithCallbackFuture<'a>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, req: Req) -> Self::Future {
		let fut = self.inner.call(req);

		DownloadWithCallbackFuture::new(fut, self.callback, self.max_body_len)
	}
}

/// The body length Filen's `X-Cl` header declares, which progress is reported against.
pub(crate) fn real_content_length(headers: &reqwest::header::HeaderMap) -> Option<u64> {
	headers
		.get("X-Cl")
		.and_then(|h| h.to_str().ok().and_then(|h| str::parse::<u64>(h).ok()))
}

/// The error a failed allocation for a response body is: not retried, since a second attempt
/// needs the same memory.
pub(crate) fn body_alloc_error(e: TryReserveError) -> RetryError<Error> {
	RetryError::NoRetry(Error::custom_with_source(
		ErrorKind::InsufficientMemory,
		e,
		Some("failed to allocate memory for response body"),
	))
}

/// Makes room in `collected` for `additional` more bytes, failing cleanly instead of aborting the
/// process when the allocator refuses. The initial capacity comes from `X-Cl`, which may be
/// missing or understate the body, so every chunk past it grows the buffer through here.
fn reserve_for_chunk(collected: &mut Vec<u8>, additional: usize) -> Result<(), RetryError<Error>> {
	collected.try_reserve(additional).map_err(body_alloc_error)
}

/// Appends `chunk` to `collected`, refusing a body that would grow past `max_body_len` before
/// any memory is reserved for it.
fn append_chunk(
	collected: &mut Vec<u8>,
	chunk: &[u8],
	max_body_len: Option<usize>,
) -> Result<(), RetryError<Error>> {
	if let Some(max_body_len) = max_body_len
		&& collected.len().saturating_add(chunk.len()) > max_body_len
	{
		return Err(RetryError::NoRetry(Error::custom(
			ErrorKind::Response,
			"download body exceeded the maximum expected chunk size",
		)));
	}
	reserve_for_chunk(collected, chunk.len())?;
	collected.extend_from_slice(chunk);
	Ok(())
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod boxed {
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	use crate::clock::Instant;
	use futures::future::LocalBoxFuture;

	use super::{append_chunk, body_alloc_error, real_content_length};
	use crate::{
		Error, ErrorKind,
		auth::http::{fetch_timeout::TimedResponse, retry::RetryError},
	};

	use crate::consts::CALLBACK_INTERVAL;

	#[pin_project::pin_project]
	pub(crate) struct DownloadWithCallbackFuture<'a> {
		#[pin]
		fut: LocalBoxFuture<'a, Result<Vec<u8>, RetryError<Error>>>,
	}

	impl<'a> DownloadWithCallbackFuture<'a> {
		pub(super) fn new<SFut, F>(
			inner: SFut,
			callback: Option<&'a F>,
			max_body_len: Option<usize>,
		) -> Self
		where
			SFut: Future<Output = Result<TimedResponse, RetryError<Error>>> + 'a,
			F: Fn(u64, Option<u64>) + ?Sized + 'a,
		{
			let fut = Box::pin(async move {
				let resp = inner.await?;

				let real_content_length = real_content_length(resp.headers());
				let content_length: usize = real_content_length
					.unwrap_or_default()
					.try_into()
					.map_err(|e| {
						RetryError::NoRetry(Error::custom_with_source(
							ErrorKind::InsufficientMemory,
							e,
							Some("content length too large"),
						))
					})?;

				let mut collected =
					Vec::try_with_capacity(content_length).map_err(body_alloc_error)?;
				let mut stream = resp.bytes_stream();
				let mut last_update_time = Instant::now();
				// fails fast once the body stops arriving, as a read timeout does on the other
				// targets
				while let Some(chunk_res) = stream
					.next_chunk()
					.await
					.map_err(|timeout| RetryError::NoRetry(timeout.into()))?
				{
					let chunk = match chunk_res {
						Ok(c) => c,
						// NOTE: opposite polarity from the native pipeline (which fails fast
						// on timeouts and retries other transport loss) and no truncation
						// check — the truncated-body class is intentionally unhandled on
						// wasm; see full.rs's wasm arm.
						Err(e) => {
							if e.is_timeout() {
								return Err(RetryError::Retry(e.into()));
							}
							return Err(RetryError::NoRetry(e.into()));
						}
					};
					append_chunk(&mut collected, &chunk, max_body_len)?;
					if last_update_time.elapsed() >= CALLBACK_INTERVAL
						&& let Some(callback) = &callback
					{
						callback(collected.len() as u64, real_content_length);
						last_update_time = Instant::now();
					}
				}
				// Fire a final callback with the full collected length, mirroring the native
				// path's `Poll::Ready(None)` branch. Without this, a chunk that arrives within
				// CALLBACK_INTERVAL reports no progress, so fast wasm downloads sit at 0% until
				// completion.
				if let Some(callback) = &callback {
					callback(collected.len() as u64, real_content_length);
				}
				Ok(collected)
			});
			DownloadWithCallbackFuture { fut }
		}
	}

	impl Future for DownloadWithCallbackFuture<'_> {
		type Output = Result<Vec<u8>, RetryError<Error>>;

		fn poll(
			self: std::pin::Pin<&mut Self>,
			cx: &mut std::task::Context<'_>,
		) -> std::task::Poll<Self::Output> {
			self.project().fut.poll(cx)
		}
	}
}
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) use boxed::*;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod native {
	use std::{
		task::{Context, Poll},
		time::Instant,
	};

	use http_body::Body;

	use super::{append_chunk, body_alloc_error, real_content_length};
	use crate::{Error, ErrorKind, auth::http::retry::RetryError, consts::CALLBACK_INTERVAL};

	#[pin_project::pin_project(project = DownloadWithCallbackFutureStateProj)]
	enum DownloadWithCallbackFutureState<S> {
		AwaitingInner(#[pin] S),
		ReadingBody {
			#[pin]
			body: reqwest::Body,
			collected: Vec<u8>,
			last_update_time: Instant,
			real_content_length: Option<u64>,
			/// The URL the response came from, for the error a failed read of its body is.
			url: reqwest::Url,
			// The transport-level declared length (Content-Length via the body's size hint), NOT
			// `X-Cl`: `real_content_length` is Filen's application header and does not describe
			// the wire body.
			expected: Option<u64>,
		},
	}

	#[pin_project::pin_project(project = DownloadWithCallbackFutureProj)]
	pub(crate) struct DownloadWithCallbackFuture<'a, S, F: ?Sized> {
		callback: Option<&'a F>,
		max_body_len: Option<usize>,
		#[pin]
		state: DownloadWithCallbackFutureState<S>,
	}

	impl<'a, S, F> DownloadWithCallbackFuture<'a, S, F>
	where
		S: Future<Output = Result<reqwest::Response, RetryError<Error>>>,
		F: Fn(u64, Option<u64>) + ?Sized,
	{
		pub(crate) fn new(inner: S, callback: Option<&'a F>, max_body_len: Option<usize>) -> Self {
			Self {
				callback,
				max_body_len,
				state: DownloadWithCallbackFutureState::AwaitingInner(inner),
			}
		}
	}

	impl<S, F> Future for DownloadWithCallbackFuture<'_, S, F>
	where
		S: Future<Output = Result<reqwest::Response, RetryError<Error>>>,
		F: Fn(u64, Option<u64>) + ?Sized,
	{
		type Output = Result<Vec<u8>, RetryError<Error>>;

		fn poll(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
			let mut this = self.project();
			loop {
				match this.state.as_mut().project() {
					DownloadWithCallbackFutureStateProj::AwaitingInner(fut) => match fut.poll(cx) {
						Poll::Ready(Ok(response)) => {
							let real_content_length = real_content_length(response.headers());
							let content_length: usize = real_content_length
								.unwrap_or_default()
								.try_into()
								.map_err(|e| {
									RetryError::NoRetry(Error::custom_with_source(
										ErrorKind::InsufficientMemory,
										e,
										Some("content length too large"),
									))
								})?;
							let url = response.url().clone();
							let (_, body) = http::Response::from(response).into_parts();
							let collected =
								Vec::try_with_capacity(content_length).map_err(body_alloc_error)?;
							let expected = body.size_hint().exact();
							this.state
								.set(DownloadWithCallbackFutureState::ReadingBody {
									body,
									collected,
									last_update_time: Instant::now(),
									real_content_length,
									url,
									expected,
								});
						}
						Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
						Poll::Pending => return Poll::Pending,
					},
					DownloadWithCallbackFutureStateProj::ReadingBody {
						mut body,
						collected,
						last_update_time,
						real_content_length,
						url,
						expected,
					} => loop {
						match body.as_mut().poll_frame(cx) {
							Poll::Ready(Some(Ok(frame))) => {
								if let Some(chunk) = frame.data_ref()
									&& let Err(e) =
										append_chunk(collected, chunk, *this.max_body_len)
								{
									return Poll::Ready(Err(e));
								}
								if last_update_time.elapsed() >= CALLBACK_INTERVAL
									&& let Some(callback) = &this.callback
								{
									callback(collected.len() as u64, *real_content_length);
									*last_update_time = Instant::now();
								}
							}
							Poll::Ready(Some(Err(e))) => {
								// A mid-body read timeout must fail fast, not retry: the request
								// timeout classification (see execute_request) treats timeouts as
								// non-retryable, and retrying a stalled stream would burn another
								// full read timeout per attempt. Every other mid-body failure
								// (connection reset, incomplete framing — and, over-broadly but
								// bounded by MAX_RETRIES, decompression errors) is classified as
								// transient transport loss and redriven.
								// A body error names no URL of its own (reqwest sets one only on errors
								// before the response), so it gets the request's: what tells the sync
								// engine which server it failed on (`sync_engine::apply::reach`).
								return Poll::Ready(Err(RetryError::from_retryable(
									!e.is_timeout(),
									Error::from(e.with_url(url.clone())),
								)));
							}
							Poll::Ready(None) => {
								// Clean EOF short of the declared length = truncated body.
								// DEFENSIVE today: reqwest's `http2` feature is off in this
								// workspace and h1 surfaces truncation as an error above (see
								// full.rs for the full rationale).
								if let Some(expected) = *expected
									&& (collected.len() as u64) < expected
								{
									return Poll::Ready(Err(RetryError::Retry(Error::custom(
										ErrorKind::Response,
										format!(
											"response body truncated: got {} of {expected} bytes",
											collected.len()
										),
									))));
								}
								if let Some(callback) = this.callback {
									callback(collected.len() as u64, *real_content_length);
								}
								return Poll::Ready(Ok(std::mem::take(collected)));
							}
							Poll::Pending => return Poll::Pending,
						}
					},
				}
			}
		}
	}
}
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use native::*;
use tower::{Layer, Service};

#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod tests {
	use std::collections::TryReserveError;

	use futures::executor::block_on;

	use super::{DownloadWithCallbackFuture, append_chunk, reserve_for_chunk};
	use crate::{Error, ErrorKind, auth::http::retry::RetryError};

	// A concrete callback type so `None` can be typed without a live callback.
	type NoCallback = fn(u64, Option<u64>);

	fn response_with_body(body: Vec<u8>, x_content_length: &str) -> reqwest::Response {
		let http_resp = http::Response::builder()
			.header("X-Cl", x_content_length)
			.body(body)
			.expect("valid response");
		reqwest::Response::from(http_resp)
	}

	fn run(response: reqwest::Response, max_body_len: Option<usize>) -> Result<Vec<u8>, Error> {
		let fut = DownloadWithCallbackFuture::new(
			std::future::ready(Ok::<_, RetryError<Error>>(response)),
			None::<&NoCallback>,
			max_body_len,
		);
		block_on(fut).map_err(|e| match e {
			RetryError::Retry(e) | RetryError::RetryAfterBackoff(e) | RetryError::NoRetry(e) => e,
		})
	}

	/// A streamed body larger than the cap must fail instead of being buffered unbounded — this is
	/// the memory-budget bypass a misbehaving egest node could otherwise exploit (X-Cl is
	/// server-controlled, here understating the real body).
	#[test]
	fn body_exceeding_cap_errors() {
		let cap = 100;
		let response = response_with_body(vec![7u8; cap + 50], "20");
		assert!(
			run(response, Some(cap)).is_err(),
			"a body over the cap must error"
		);
	}

	/// A body within the cap is collected normally.
	#[test]
	fn body_within_cap_succeeds() {
		let cap = 1000;
		let response = response_with_body(vec![7u8; 200], "200");
		let body = run(response, Some(cap)).expect("a body within the cap must succeed");
		assert_eq!(body.len(), 200);
	}

	/// Without `X-Cl` the buffer starts empty and grows chunk by chunk; every chunk of a streamed
	/// body must still be collected, in order.
	#[test]
	fn body_without_x_cl_grows_to_the_full_body() {
		let chunks: Vec<Result<Vec<u8>, std::io::Error>> =
			(0u8..4).map(|i| Ok(vec![i; 3000])).collect();
		let http_resp = http::Response::builder()
			.body(reqwest::Body::wrap_stream(futures::stream::iter(chunks)))
			.expect("valid response");
		let body = run(reqwest::Response::from(http_resp), None)
			.expect("a body without X-Cl must be collected");
		let expected: Vec<u8> = (0u8..4).flat_map(|i| [i; 3000]).collect();
		assert_eq!(body, expected);
	}

	/// A chunk the allocator cannot make room for fails the request with InsufficientMemory,
	/// not retried, instead of aborting the process.
	#[test]
	fn growth_the_allocator_refuses_is_insufficient_memory_and_not_retried() {
		let mut collected = vec![0u8; 16];
		match reserve_for_chunk(&mut collected, usize::MAX) {
			Err(RetryError::NoRetry(e)) => {
				assert_eq!(e.kind(), ErrorKind::InsufficientMemory);
				assert!(
					e.to_string().starts_with(
						"Error of kind InsufficientMemory: context: failed to allocate memory for \
						 response body, error: "
					),
					"unexpected message: {e}"
				);
				assert!(
					e.downcast_ref::<TryReserveError>().is_some(),
					"the allocator's error is kept as the source"
				);
			}
			Err(RetryError::Retry(e) | RetryError::RetryAfterBackoff(e)) => {
				panic!("a refused allocation must not be retried: {e}")
			}
			Ok(()) => panic!("reserving usize::MAX bytes must fail"),
		}
		assert_eq!(
			collected,
			vec![0u8; 16],
			"a failed reserve leaves the buffer as it was"
		);
	}

	/// A chunk that would take the body past the cap is refused before any memory is reserved for
	/// it, leaving the buffer as it was.
	#[test]
	fn chunk_past_the_cap_is_refused_before_reserving() {
		let mut collected = Vec::with_capacity(8);
		collected.extend_from_slice(&[1u8; 8]);
		match append_chunk(&mut collected, &[2u8; 4096], Some(100)) {
			Err(RetryError::NoRetry(e)) => assert_eq!(e.kind(), ErrorKind::Response),
			Err(RetryError::Retry(e) | RetryError::RetryAfterBackoff(e)) => {
				panic!("a body over the cap must not be retried: {e}")
			}
			Ok(()) => panic!("a chunk past the cap must be refused"),
		}
		assert_eq!(collected, [1u8; 8]);
		assert_eq!(
			collected.capacity(),
			8,
			"nothing is reserved for a refused chunk"
		);
	}

	/// A chunk that brings the body exactly to the cap is still accepted.
	#[test]
	fn chunk_reaching_the_cap_exactly_is_accepted() {
		let mut collected = vec![1u8; 60];
		append_chunk(&mut collected, &[2u8; 40], Some(100)).expect("a body at the cap is allowed");
		assert_eq!(collected.len(), 100);
	}

	/// With no cap the full body is collected, preserving the behavior of the non-chunk callers.
	#[test]
	fn uncapped_collects_full_body() {
		let response = response_with_body(vec![7u8; 5000], "5000");
		let body = run(response, None).expect("an uncapped download must succeed");
		assert_eq!(body.len(), 5000);
	}

	/// Same polarity pin as full.rs's connection-loss test, for THIS pipeline: the large-response
	/// endpoints (v3/dir/content and friends) and chunk downloads flow through
	/// `DownloadWithCallbackFuture`, so a truncated body here must classify Retry — this is the
	/// pipeline the 2026-08-16 nightly failure actually took.
	#[tokio::test]
	async fn mid_body_connection_loss_is_retryable() {
		use tokio::{
			io::{AsyncReadExt, AsyncWriteExt},
			net::TcpListener,
		};

		let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move {
			let (mut socket, _) = listener.accept().await.unwrap();
			let mut buf = [0u8; 1024];
			let _ = socket.read(&mut buf).await;
			// Promise 100 bytes, send only a few, then close the connection so the body read
			// ends in a transport error rather than a timeout.
			let head = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\npart";
			socket.write_all(head.as_bytes()).await.unwrap();
			socket.flush().await.unwrap();
		});

		let client = crate::auth::http::ClientConfig::default()
			.build_reqwest_client()
			.unwrap();
		let response = client.get(format!("http://{addr}/")).send().await.unwrap();

		let fut = DownloadWithCallbackFuture::new(
			std::future::ready(Ok::<_, RetryError<Error>>(response)),
			None::<&NoCallback>,
			None,
		);
		match fut.await {
			Err(RetryError::Retry(_)) => {}
			Err(RetryError::RetryAfterBackoff(e)) => {
				panic!("a body-read failure is not a pre-send connect failure: {e}")
			}
			Err(RetryError::NoRetry(e)) => {
				panic!("a connection lost mid-body must be Retry, but was NoRetry: {e}")
			}
			Ok(body) => panic!(
				"a body truncated by connection loss must not be accepted (got {} bytes)",
				body.len()
			),
		}
	}
}
