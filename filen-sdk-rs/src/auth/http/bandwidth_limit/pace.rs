//! The bandwidth limits on the web, where a body cannot be paced as it streams: a chunk goes out,
//! or comes in, whole, at the link's speed, and the limiter lets the next one go once that chunk's
//! bytes are through, so the rate holds on average over chunks. A file's chunk waits before its
//! memory is taken (`Chunk::reserve`); a job's request waits here, outside the transfer gate,
//! holding no place in it; a read the user waits on does not wait at all.

use std::task::{Context, Poll};

use bytes::Bytes;
use futures::future::Either;
use tower::{Layer, Service, ServiceExt};

use crate::{network::TransferNet, util::MaybeSendBoxFuture};

use super::super::{Request, RequestMethod, limit::RateLimiter, retry::Replayable};

/// Whether a request of `net` is paced by `limiter` here (see [`TransferNet::paced_per_request`]).
fn paced(limiter: &RateLimiter, net: Option<&TransferNet>) -> bool {
	!limiter.is_unlimited() && net.is_none_or(TransferNet::paced_per_request)
}

/// Waits for an upload's body to be let through before it is sent.
#[derive(Clone, Copy)]
pub(crate) struct PaceUploadLayer<'a>(pub(crate) &'a RateLimiter);

impl<'a, S> Layer<S> for PaceUploadLayer<'a> {
	type Service = PaceUpload<'a, S>;

	fn layer(&self, inner: S) -> Self::Service {
		PaceUpload {
			inner,
			limiter: self.0,
		}
	}
}

#[derive(Clone)]
pub(crate) struct PaceUpload<'a, S> {
	inner: S,
	limiter: &'a RateLimiter,
}

impl<'a, S> Service<Request<Bytes, reqwest::Url>> for PaceUpload<'a, S>
where
	S: Service<Request<Bytes, reqwest::Url>> + Clone + 'a,
	S::Future: 'a,
{
	type Response = S::Response;
	type Error = S::Error;
	type Future = Either<S::Future, MaybeSendBoxFuture<'a, Result<S::Response, S::Error>>>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, request: Request<Bytes, reqwest::Url>) -> Self::Future {
		if !paced(self.limiter, request.transfer()) {
			return Either::Left(self.inner.call(request));
		}
		let len = match &request.method {
			RequestMethod::Post(body) => body.len(),
			RequestMethod::Get => 0,
		};
		let limiter = self.limiter;
		// The wait comes before the send, so the service that sends is asked to be ready after it.
		let ready = self.inner.clone();
		let inner = std::mem::replace(&mut self.inner, ready);
		Either::Right(Box::pin(async move {
			limiter.pace(u64::try_from(len).unwrap_or(u64::MAX)).await;
			inner.oneshot(request).await
		}))
	}
}

/// Waits, once a download's body is in, for its bytes to be let through.
#[derive(Clone, Copy)]
pub(crate) struct PaceDownloadLayer<'a>(pub(crate) &'a RateLimiter);

impl<'a, S> Layer<S> for PaceDownloadLayer<'a> {
	type Service = PaceDownload<'a, S>;

	fn layer(&self, inner: S) -> Self::Service {
		PaceDownload {
			inner,
			limiter: self.0,
		}
	}
}

#[derive(Clone)]
pub(crate) struct PaceDownload<'a, S> {
	inner: S,
	limiter: &'a RateLimiter,
}

impl<'a, S, R> Service<R> for PaceDownload<'a, S>
where
	S: Service<R>,
	S::Response: AsRef<[u8]>,
	S::Future: 'a,
	R: Replayable,
{
	type Response = S::Response;
	type Error = S::Error;
	type Future = Either<S::Future, MaybeSendBoxFuture<'a, Result<S::Response, S::Error>>>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, request: R) -> Self::Future {
		if !paced(self.limiter, request.transfer()) {
			return Either::Left(self.inner.call(request));
		}
		let answer = self.inner.call(request);
		let limiter = self.limiter;
		Either::Right(Box::pin(async move {
			let body = answer.await?;
			let len = u64::try_from(body.as_ref().len()).unwrap_or(u64::MAX);
			limiter.pace(len).await;
			Ok(body)
		}))
	}
}
