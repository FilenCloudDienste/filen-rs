use std::{
	collections::VecDeque,
	num::NonZeroUsize,
	pin::Pin,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	task::{Context, Poll},
	time::Duration,
};

use bytes::Bytes;
use futures::{StreamExt, future, stream};
use http_body::{Frame, SizeHint};
use serde::{Deserialize, Serialize};
use tower::{Layer, Service, ServiceExt};

use super::{BatchLimits, ListingBatch, ListingSink, SinkStop, StreamDecodeLayer};
use crate::{
	Error, ErrorKind,
	auth::http::{
		Request, RequestMethod, ResponseType,
		retry::{RetryError, RetryMapLayer, RetryPolicy},
		tower_wasm_time::tps_budget::TpsBudget,
	},
	util::MaybeSendBoxFuture,
};

#[derive(Serialize, Deserialize, Debug, PartialEq, Eq, Clone)]
struct Dir {
	uuid: u32,
	name: String,
}

fn mp<T: Serialize + ?Sized>(value: &T) -> Vec<u8> {
	let mut buf = Vec::new();
	value
		.serialize(
			&mut rmp_serde::Serializer::new(&mut buf)
				.with_struct_map()
				.with_human_readable(),
		)
		.unwrap();
	buf
}

fn dirs(n: u32) -> Vec<Dir> {
	(0..n)
		.map(|i| Dir {
			uuid: i,
			name: format!("dir {i}"),
		})
		.collect()
}

/// `{status: true, data: {folders: dirs(n), files: []}}`
fn body(n: u32) -> Vec<u8> {
	let mut body = vec![0x82];
	body.extend(mp("status"));
	body.extend(mp(&true));
	body.extend(mp("data"));
	body.push(0x82);
	body.extend(mp("folders"));
	body.extend(mp(&dirs(n)));
	body.extend(mp("files"));
	body.extend(mp::<[Dir]>(&[]));
	body
}

fn two_per_batch() -> BatchLimits {
	BatchLimits {
		items: NonZeroUsize::new(2).unwrap(),
		bytes: NonZeroUsize::MAX,
	}
}

/// An inner service answering each attempt with the next scripted response, and counting the
/// chunks the decoder pulled from the bodies [`Scripted::new`] streams. Every attempt must ask
/// for the msgpack body the layer decodes.
#[derive(Clone)]
struct Scripted {
	responses: Arc<Mutex<VecDeque<reqwest::Response>>>,
	calls: Arc<AtomicUsize>,
	pulled: Arc<AtomicUsize>,
}

impl Scripted {
	/// Each attempt's body, its chunks streamed as given.
	fn new(bodies: impl IntoIterator<Item = Vec<Bytes>>) -> Self {
		let pulled = Arc::<AtomicUsize>::default();
		let responses = bodies
			.into_iter()
			.map(|chunks| {
				let pulled = Arc::clone(&pulled);
				streamed(stream::iter(chunks).map(move |chunk| {
					pulled.fetch_add(1, Ordering::SeqCst);
					Ok(chunk)
				}))
			})
			.collect();
		Self {
			responses: Arc::new(Mutex::new(responses)),
			calls: Arc::default(),
			pulled,
		}
	}

	fn responses(responses: impl IntoIterator<Item = reqwest::Response>) -> Self {
		Self {
			responses: Arc::new(Mutex::new(responses.into_iter().collect())),
			calls: Arc::default(),
			pulled: Arc::default(),
		}
	}
}

fn streamed(
	body: impl futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + Sync + 'static,
) -> reqwest::Response {
	reqwest::Response::from(http::Response::new(reqwest::Body::wrap_stream(body)))
}

/// A body that declares `declared` bytes and ends cleanly after `chunks`, as a connection closed
/// early without an error does.
struct ShortBody {
	chunks: VecDeque<Bytes>,
	declared: u64,
}

impl http_body::Body for ShortBody {
	type Data = Bytes;
	type Error = std::io::Error;

	fn poll_frame(
		self: Pin<&mut Self>,
		_cx: &mut Context<'_>,
	) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
		Poll::Ready(
			self.get_mut()
				.chunks
				.pop_front()
				.map(|c| Ok(Frame::data(c))),
		)
	}

	fn size_hint(&self) -> SizeHint {
		SizeHint::with_exact(self.declared)
	}
}

impl Service<Request<(), ()>> for Scripted {
	type Response = reqwest::Response;
	type Error = RetryError<Error>;
	type Future = future::Ready<Result<reqwest::Response, RetryError<Error>>>;

	fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		Poll::Ready(Ok(()))
	}

	fn call(&mut self, req: Request<(), ()>) -> Self::Future {
		assert_eq!(req.response_type, ResponseType::Large);
		self.calls.fetch_add(1, Ordering::SeqCst);
		future::ready(Ok(self
			.responses
			.lock()
			.unwrap()
			.pop_front()
			.expect("an attempt the test scripted")))
	}
}

fn chunked(body: &[u8], size: usize) -> Vec<Bytes> {
	body.chunks(size).map(Bytes::copy_from_slice).collect()
}

/// A sink that records what it got, can stop at a given batch and can take a while per batch.
#[derive(Default)]
struct Recording {
	dirs: Mutex<Vec<Dir>>,
	resets: AtomicUsize,
	batches: AtomicUsize,
	stop_at_batch: Option<usize>,
	per_batch: Option<Duration>,
	pulled: Option<Arc<AtomicUsize>>,
	/// Whether the body was read on while a batch was being taken.
	read_during_batch: Mutex<bool>,
}

impl ListingSink for Recording {
	type Dir = Dir;
	type File = Dir;

	fn reset(&self) {
		self.resets.fetch_add(1, Ordering::SeqCst);
		self.dirs.lock().unwrap().clear();
	}

	fn on_batch(
		&self,
		batch: ListingBatch<Dir, Dir>,
	) -> MaybeSendBoxFuture<'_, Result<(), SinkStop>> {
		Box::pin(async move {
			let batch_number = self.batches.fetch_add(1, Ordering::SeqCst) + 1;
			if self.stop_at_batch == Some(batch_number) {
				return Err(SinkStop);
			}
			let pulled_before = self.pulled.as_ref().map(|p| p.load(Ordering::SeqCst));
			if let Some(per_batch) = self.per_batch {
				tokio::time::sleep(per_batch).await;
			}
			let pulled_after = self.pulled.as_ref().map(|p| p.load(Ordering::SeqCst));
			if pulled_before != pulled_after {
				*self.read_during_batch.lock().unwrap() = true;
			}
			match batch {
				ListingBatch::Dirs(dirs) => self.dirs.lock().unwrap().extend(dirs),
				ListingBatch::Files(_) => {}
			}
			Ok(())
		})
	}
}

async fn run(inner: Scripted, sink: &Recording) -> Result<(), Error> {
	let layer = StreamDecodeLayer {
		sink,
		callback: None,
		limits: two_per_batch(),
	};
	RetryMapLayer::new(RetryPolicy::new(TpsBudget::default()))
		.layer(layer.layer(inner))
		.oneshot(Request::new(RequestMethod::Get, (), reqwest::Client::new()))
		.await
}

#[tokio::test(start_paused = true)]
async fn a_body_cut_in_the_second_batch_and_retried_ends_with_one_copy() {
	let full = body(5);
	// past the first batch's two dirs, inside the fourth dir
	let folders_start =
		full.len() - mp(&dirs(5)).len() - mp("files").len() - mp::<[Dir]>(&[]).len();
	let one_dir = mp(&dirs(1)[0]).len();
	// the array's header, three whole dirs, then three bytes of the fourth
	let cut = folders_start + 1 + 3 * one_dir + 3;
	let inner = Scripted::new([chunked(&full[..cut], 7), chunked(&full, 7)]);
	let sink = Recording::default();

	run(inner.clone(), &sink).await.unwrap();

	assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
	assert_eq!(sink.resets.load(Ordering::SeqCst), 2);
	// one batch from the cut attempt, three from the full one
	assert_eq!(sink.batches.load(Ordering::SeqCst), 4);
	assert_eq!(*sink.dirs.lock().unwrap(), dirs(5));
}

#[tokio::test(start_paused = true)]
async fn a_sink_stop_in_the_second_batch_does_not_download_again() {
	let full = body(5);
	let inner = Scripted::new([chunked(&full, 7), chunked(&full, 7)]);
	let sink = Recording {
		stop_at_batch: Some(2),
		..Recording::default()
	};

	let e = run(inner.clone(), &sink).await.unwrap_err();

	assert_eq!(e.kind(), ErrorKind::Internal);
	assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
	assert_eq!(sink.resets.load(Ordering::SeqCst), 1);
	assert_eq!(*sink.dirs.lock().unwrap(), dirs(2));
}

#[tokio::test(start_paused = true)]
async fn the_body_is_not_read_while_a_batch_is_being_taken() {
	let full = body(6);
	let inner = Scripted::new([chunked(&full, 3)]);
	let sink = Recording {
		per_batch: Some(Duration::from_secs(1)),
		pulled: Some(Arc::clone(&inner.pulled)),
		..Recording::default()
	};
	let started = tokio::time::Instant::now();

	run(inner.clone(), &sink).await.unwrap();

	assert_eq!(sink.batches.load(Ordering::SeqCst), 3);
	assert!(!*sink.read_during_batch.lock().unwrap());
	assert!(started.elapsed() >= Duration::from_secs(3));
	assert_eq!(*sink.dirs.lock().unwrap(), dirs(6));
}

#[tokio::test(start_paused = true)]
async fn a_failed_envelope_after_the_lists_is_an_error_without_a_retry() {
	let mut failed = vec![0x82];
	failed.extend(mp("data"));
	failed.push(0x82);
	failed.extend(mp("folders"));
	failed.extend(mp(&dirs(3)));
	failed.extend(mp("files"));
	failed.extend(mp::<[Dir]>(&[]));
	failed.extend(mp("code"));
	failed.extend(mp("folder_not_found"));
	let inner = Scripted::new([chunked(&failed, 5)]);
	let sink = Recording::default();

	let e = run(inner.clone(), &sink).await.unwrap_err();

	assert_eq!(e.server_code().as_deref(), Some("folder_not_found"));
	assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_complete_listing_short_of_the_declared_length_is_retried() {
	let full = body(5);
	let short = ShortBody {
		chunks: chunked(&full, 7).into(),
		declared: u64::try_from(full.len()).unwrap() + 10,
	};
	let inner = Scripted::responses([
		reqwest::Response::from(http::Response::new(reqwest::Body::wrap(short))),
		streamed(stream::iter(chunked(&full, 7)).map(Ok)),
	]);
	let sink = Recording::default();

	run(inner.clone(), &sink).await.unwrap();

	assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
	assert_eq!(*sink.dirs.lock().unwrap(), dirs(5));
}

#[tokio::test(start_paused = true)]
async fn a_failed_body_read_is_retried() {
	let full = body(5);
	let failing = stream::iter(chunked(&full[..20], 7))
		.map(Ok)
		.chain(stream::once(future::ready(Err(std::io::Error::from(
			std::io::ErrorKind::ConnectionReset,
		)))));
	let inner = Scripted::responses([
		streamed(failing),
		streamed(stream::iter(chunked(&full, 7)).map(Ok)),
	]);
	let sink = Recording::default();

	run(inner.clone(), &sink).await.unwrap();

	assert_eq!(inner.calls.load(Ordering::SeqCst), 2);
	assert_eq!(*sink.dirs.lock().unwrap(), dirs(5));
}

#[tokio::test(start_paused = true)]
async fn a_body_read_timeout_is_not_retried() {
	let full = body(5);
	let timing_out = stream::iter(chunked(&full[..20], 7))
		.map(Ok)
		.chain(stream::once(future::ready(Err(std::io::Error::from(
			std::io::ErrorKind::TimedOut,
		)))));
	let inner = Scripted::responses([
		streamed(timing_out),
		streamed(stream::iter(chunked(&full, 7)).map(Ok)),
	]);
	let sink = Recording::default();

	let e = run(inner.clone(), &sink).await.unwrap_err();

	assert_eq!(inner.calls.load(Ordering::SeqCst), 1);
	assert_eq!(e.kind(), ErrorKind::Reqwest);
}
