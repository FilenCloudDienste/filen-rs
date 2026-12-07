//! Decodes a msgpack listing response as its body arrives and hands the items to a
//! [`ListingSink`] in batches, so neither the encoded body nor the whole decoded listing is ever
//! held at once.
//!
//! [`StreamDecodeLayer`] takes the place of the buffered pair, `DownloadWithCallbackLayer` and
//! `DeserializeLayer`, in a request's stack and keeps their failure classes: a truncated body is
//! retried, a complete one that is not a listing is not, and a failed envelope maps as
//! [`response_error_into_retry`](super::deserialize::response_error_into_retry) does. A failed
//! envelope can come after batches were handed on, so a sink keeps what it got until the
//! request returns.

use std::task::{Context, Poll};

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use crate::clock::Instant;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use futures::StreamExt;
use serde::de::DeserializeOwned;
use tower::{Layer, Service};

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::time::Instant;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use crate::auth::http::fetch_timeout::TimedBody;

use crate::{
	Error, ErrorKind,
	auth::http::{
		AttemptResponse, ProgressCallback, Request,
		deserialize::{Msgpack, WireFormat},
		download_body::callback::real_content_length,
		retry::RetryError,
	},
	consts::{CALLBACK_INTERVAL, LISTING_BATCH_MAX_BYTES, LISTING_BATCH_MAX_ITEMS},
	util::{MaybeSend, MaybeSendBoxFuture, MaybeSendSync},
};

mod decoder;
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod tests;

pub(crate) use decoder::ListingBatch;
use decoder::{BatchLimits, ListingDecoder};

/// What a [`ListingSink`] returns to stop the listing. The sink keeps the reason itself, for its
/// owner to take once the request returns; the request fails without being retried, since a
/// second download would reach the same sink.
#[derive(Debug)]
pub(crate) struct SinkStop;

/// Where a streamed listing's items go, a batch at a time.
pub(crate) trait ListingSink: MaybeSendSync {
	/// An element of the response's `folders` array.
	type Dir: DeserializeOwned + MaybeSend;
	/// An element of the response's `files` array.
	type File: DeserializeOwned + MaybeSend;

	/// Drops everything handed on so far: called as each attempt of the request starts, so a
	/// retried download does not deliver its items twice.
	fn reset(&self);

	/// Takes the next batch. The body is not read further until the returned future resolves.
	fn on_batch(
		&self,
		batch: ListingBatch<Self::Dir, Self::File>,
	) -> MaybeSendBoxFuture<'_, Result<(), SinkStop>>;
}

/// The layer that streams a listing response into `sink`, reporting progress to `callback` as
/// `DownloadWithCallbackLayer` does: the bytes received so far and the body's `X-Cl`. It asks the
/// server for the msgpack body it decodes, as a [`Msgpack`] `DeserializeLayer` does.
pub(crate) struct StreamDecodeLayer<'a, S> {
	sink: &'a S,
	callback: Option<&'a ProgressCallback<'a>>,
	limits: BatchLimits,
}

impl<S> Clone for StreamDecodeLayer<'_, S> {
	fn clone(&self) -> Self {
		*self
	}
}

impl<S> Copy for StreamDecodeLayer<'_, S> {}

impl<'a, S> StreamDecodeLayer<'a, S> {
	pub(crate) fn new(sink: &'a S, callback: Option<&'a ProgressCallback<'a>>) -> Self {
		Self {
			sink,
			callback,
			limits: BatchLimits {
				items: LISTING_BATCH_MAX_ITEMS,
				bytes: LISTING_BATCH_MAX_BYTES,
			},
		}
	}
}

impl<'a, Inner, S> Layer<Inner> for StreamDecodeLayer<'a, S> {
	type Service = StreamDecodeService<'a, Inner, S>;

	fn layer(&self, inner: Inner) -> Self::Service {
		StreamDecodeService {
			inner,
			layer: *self,
		}
	}
}

pub(crate) struct StreamDecodeService<'a, Inner, S> {
	inner: Inner,
	layer: StreamDecodeLayer<'a, S>,
}

impl<Inner, S> Clone for StreamDecodeService<'_, Inner, S>
where
	Inner: Clone,
{
	fn clone(&self) -> Self {
		Self {
			inner: self.inner.clone(),
			layer: self.layer,
		}
	}
}

impl<'a, Inner, Body, Url, S> Service<Request<Body, Url>> for StreamDecodeService<'a, Inner, S>
where
	Inner: Service<Request<Body, Url>, Response = AttemptResponse, Error = RetryError<Error>>,
	Inner::Future: MaybeSend + 'a,
	S: ListingSink,
{
	type Response = ();
	type Error = RetryError<Error>;
	type Future = MaybeSendBoxFuture<'a, Result<(), RetryError<Error>>>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, req: Request<Body, Url>) -> Self::Future {
		let req = Request {
			response_type: Msgpack::RESPONSE_TYPE,
			..req
		};
		let response = self.inner.call(req);
		Box::pin(stream_decode(response, self.layer))
	}
}

/// The error a failed read of the body is, as the buffered download classifies it.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn body_read_error(e: reqwest::Error, url: &reqwest::Url) -> RetryError<Error> {
	// A mid-body read timeout fails fast, as a request timeout does; every other failure is
	// transport loss and redriven, when the request can be sent a second time. The body's error
	// names no URL, so it gets the request's.
	RetryError::replayable_if(!e.is_timeout(), Error::from(e.with_url(url.clone())))
}

/// The error a failed read of the body is, as the buffered download classifies it.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn body_read_error(e: reqwest::Error, _url: &reqwest::Url) -> RetryError<Error> {
	// the opposite polarity from native, as in the buffered download's wasm arm
	RetryError::replayable_if(e.is_timeout(), Error::from(e))
}

/// One attempt: resets the sink, then decodes the body a chunk at a time, awaiting the sink on
/// each batch before it reads on.
async fn stream_decode<S: ListingSink>(
	response: impl Future<Output = Result<AttemptResponse, RetryError<Error>>>,
	layer: StreamDecodeLayer<'_, S>,
) -> Result<(), RetryError<Error>> {
	let StreamDecodeLayer {
		sink,
		callback,
		limits,
	} = layer;
	sink.reset();
	let response = response.await?;

	let content_length = real_content_length(response.headers());
	let url = response.url().clone();
	// The transport's declared length, not `X-Cl`, as the buffered download checks it. wasm
	// has no such check there either.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	let expected = response.content_length();

	let mut decoder = ListingDecoder::<S::Dir, S::File>::new(limits);
	let mut received: u64 = 0;
	let mut last_update_time = Instant::now();
	let mut body = response.bytes_stream();
	while let Some(chunk) = next_chunk(&mut body).await? {
		let chunk = chunk.map_err(|e| body_read_error(e, &url))?;
		decoder.push(&chunk)?;
		received = received.saturating_add(chunk.len() as u64);
		while let Some(batch) = decoder.next_batch()? {
			deliver(sink, batch).await?;
		}
		if last_update_time.elapsed() >= CALLBACK_INTERVAL
			&& let Some(callback) = callback
		{
			callback(received, content_length);
			last_update_time = Instant::now();
		}
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	if let Some(expected) = expected
		&& received < expected
	{
		return Err(RetryError::RetryIfReplaySafe(Error::custom(
			ErrorKind::Response,
			format!("response body truncated: got {received} of {expected} bytes"),
		)));
	}
	if let Some(callback) = callback {
		callback(received, content_length);
	}
	decoder.finish()
}

/// The next read of the body. The transport's read timeout bounds it on native.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
async fn next_chunk<B: futures::Stream + Unpin>(
	body: &mut B,
) -> Result<Option<B::Item>, RetryError<Error>> {
	Ok(body.next().await)
}

/// The next read of the body, failing fast once the body stops arriving, as a read timeout does
/// on the other targets.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
async fn next_chunk<B: futures::Stream + Unpin>(
	body: &mut TimedBody<B>,
) -> Result<Option<B::Item>, RetryError<Error>> {
	body.next_chunk()
		.await
		.map_err(|timeout| RetryError::NoRetry(timeout.into()))
}

async fn deliver<S: ListingSink>(
	sink: &S,
	batch: ListingBatch<S::Dir, S::File>,
) -> Result<(), RetryError<Error>> {
	sink.on_batch(batch).await.map_err(|SinkStop| {
		RetryError::NoRetry(Error::custom(
			ErrorKind::Internal,
			"the listing's sink stopped it",
		))
	})
}
