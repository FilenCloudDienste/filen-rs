#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::io;
use std::time::Duration;

use filen_types::{
	api::v3::{
		chat, dir, item, notes, trash,
		upload::{self, ENDPOINT as UPLOAD_ENDPOINT},
		user::{self, lock::ENDPOINT as LOCK_ENDPOINT},
	},
	error::ResponseError,
	fs::Uuid,
};
use reqwest::{StatusCode, Url};

use super::{
	DeadConnection, Replay, Request, RequestMethod, deserialize::response_error_into_retry,
	error_chain_mentions, retry::RetryError, tag_dead_connection, tag_failed_attempt,
	tag_fetch_failure, test_support::pauses,
};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use super::{dead_connection_in_chain, network_gone_in_chain};
use crate::{
	Error, ErrorKind,
	consts::{gateway_url, random_egest_url, random_ingest_url},
	network::{MAX_BACKOFF, TRANSFER_RETRY_BUDGET},
};

fn failed() -> Error {
	Error::custom(ErrorKind::Reqwest, "attempt failed")
}

/// A request of the gateway's `endpoint`, as the stacks hand one to the retry layer.
fn api(method: RequestMethod<()>, endpoint: &str) -> Request<(), Url> {
	let url = Url::parse(&gateway_url(endpoint)).unwrap();
	Request::new(method, url, reqwest::Client::new())
}

/// The chunks of a transfer, down and up, with their URLs as `api::download` and
/// `api::v3::upload` build them and marked as the calls that send them mark them.
fn chunks() -> [Request<(), Url>; 2] {
	let download = format!(
		"{}/de-1/filen-1/{}/7",
		random_egest_url(),
		Uuid::from_u128(1)
	);
	let upload = format!(
		"{}/{UPLOAD_ENDPOINT}?uuid={}&index=0&parent={}&uploadKey=k&hash=h",
		random_ingest_url(),
		Uuid::from_u128(1),
		Uuid::from_u128(2)
	);
	[
		(RequestMethod::Get, download),
		(RequestMethod::Post(()), upload),
	]
	.map(|(method, url)| {
		Request::new(method, Url::parse(&url).unwrap(), reqwest::Client::new())
			.with_replay(Replay::Transfer(crate::network::TransferNet::new(None)))
	})
}

/// The other requests that can be sent a second time: a read by GET and one by POST, an
/// idempotent write, the two that register an upload, and a lock Acquire, which its caller marks.
fn replay_safe() -> [Request<(), Url>; 6] {
	[
		api(RequestMethod::Get, user::info::ENDPOINT),
		api(RequestMethod::Post(()), dir::content::ENDPOINT),
		api(RequestMethod::Post(()), dir::create::ENDPOINT),
		api(RequestMethod::Post(()), upload::done::ENDPOINT),
		api(RequestMethod::Post(()), upload::empty::ENDPOINT),
		api(RequestMethod::Post(()), LOCK_ENDPOINT).with_replay(Replay::Safe),
	]
}

/// Requests that cannot: a create a repeat of which makes a second item, a send a repeat of which
/// answers an error, a wipe, a value set under no lock, and the lock operations other than
/// Acquire, which share its path.
fn not_replay_safe() -> [Request<(), Url>; 5] {
	[
		api(RequestMethod::Post(()), notes::tags::create::ENDPOINT),
		api(RequestMethod::Post(()), chat::send::ENDPOINT),
		api(RequestMethod::Post(()), trash::empty::ENDPOINT),
		api(RequestMethod::Post(()), item::favorite::ENDPOINT),
		api(RequestMethod::Post(()), LOCK_ENDPOINT),
	]
}

/// The instant class's ten retries.
const AT_ONCE: [Duration; 10] = [Duration::ZERO; 10];
/// The two instant retries of a lost transport under a request that is no chunk.
const TWICE_AT_ONCE: [Duration; 2] = [Duration::ZERO; 2];
const NEVER: [Duration; 0] = [];
const CONNECT_PAUSES: [Duration; 3] = [
	Duration::from_millis(200),
	Duration::from_millis(400),
	Duration::from_millis(800),
];

/// Whether a chunk of a transfer is sent again on a failure: within its transfer's budget, or not
/// at all.
#[derive(Clone, Copy, PartialEq)]
enum Chunks {
	Retried,
	Final,
}
use Chunks::{Final, Retried};

/// Asserts the pauses the retry layer sends a request again after, until it gives up, when every
/// attempt of it fails as `tag` tags it: `chunk` for the chunks of a transfer, `safe` for every
/// other request that can be sent a second time, `other` for every one that cannot.
async fn assert_pauses(
	tag: impl Fn() -> RetryError<Error>,
	chunk: Chunks,
	safe: &[Duration],
	other: &[Duration],
) {
	for request in chunks() {
		let pauses = pauses(request.clone(), &tag).await;
		match chunk {
			Final => assert_eq!(pauses, NEVER, "{}", request.url),
			Retried => {
				let total: Duration = pauses.iter().sum();
				assert!(
					// the timers round a pause up to the millisecond
					pauses
						.iter()
						.all(|pause| *pause <= MAX_BACKOFF + Duration::from_millis(1))
						&& total <= TRANSFER_RETRY_BUDGET + Duration::from_secs(1)
						&& total > TRANSFER_RETRY_BUDGET - MAX_BACKOFF,
					"{}: {pauses:?}",
					request.url
				);
			}
		}
	}
	for request in replay_safe() {
		assert_eq!(pauses(request.clone(), &tag).await, safe, "{}", request.url);
	}
	for request in not_replay_safe() {
		assert_eq!(
			pauses(request.clone(), &tag).await,
			other,
			"{}",
			request.url
		);
	}
}

/// How an attempt that failed with a status, or with none, is tagged.
type Tag = fn(Option<StatusCode>) -> RetryError<Error>;

/// The tagging of an attempt that is neither a builder nor a request error, natively and over
/// fetch: through the functions `execute_request` calls on each.
const ON_EVERY_TARGET: [Tag; 2] = [
	|status| tag_failed_attempt(status, false, false, failed()),
	|status| tag_fetch_failure(status, false, false, false, failed()),
];

/// A permanent 4xx (the egest `404 Not Found` for a missing chunk) must NOT be retried — this
/// is the regression that hung the nightly test job forever.
#[tokio::test(start_paused = true)]
async fn permanent_4xx_status_is_not_retried() {
	for status in [
		StatusCode::NOT_FOUND,
		StatusCode::FORBIDDEN,
		StatusCode::BAD_REQUEST,
		StatusCode::UNAUTHORIZED,
		StatusCode::GONE,
	] {
		for tag in ON_EVERY_TARGET {
			assert_pauses(|| tag(Some(status)), Final, &NEVER, &NEVER).await;
		}
	}
}

/// Transient statuses stay retryable: a 429, which refused the request before it was processed,
/// for every request, and a 5xx or 408, which says nothing of how far the request got, for a
/// request that can be sent a second time.
#[tokio::test(start_paused = true)]
async fn transient_statuses_are_retried() {
	for status in [
		StatusCode::INTERNAL_SERVER_ERROR,
		StatusCode::BAD_GATEWAY,
		StatusCode::SERVICE_UNAVAILABLE,
		StatusCode::GATEWAY_TIMEOUT,
		StatusCode::REQUEST_TIMEOUT,
	] {
		for tag in ON_EVERY_TARGET {
			assert_pauses(|| tag(Some(status)), Retried, &AT_ONCE, &NEVER).await;
		}
	}
	let status = StatusCode::TOO_MANY_REQUESTS;
	for tag in ON_EVERY_TARGET {
		assert_pauses(|| tag(Some(status)), Retried, &AT_ONCE, &AT_ONCE).await;
	}
}

/// Transport errors (no HTTP status): a builder or request error may have been partially sent
/// and is not retryable, a timeout included; any other transport error is, for a request that
/// can be sent a second time.
#[tokio::test(start_paused = true)]
async fn transport_errors_without_status_keep_prior_behavior() {
	let builder = || tag_failed_attempt(None, true, false, failed());
	assert_pauses(builder, Final, &NEVER, &NEVER).await;
	let request_or_timeout = || tag_failed_attempt(None, false, true, failed());
	assert_pauses(request_or_timeout, Final, &NEVER, &NEVER).await;
	for tag in ON_EVERY_TARGET {
		assert_pauses(|| tag(None), Retried, &AT_ONCE, &NEVER).await;
	}
}

/// A dead pooled connection (`DispatchGone`) failed before the request was written, so it is
/// retryable whatever the request, even though it surfaces as a request error.
#[tokio::test(start_paused = true)]
async fn dispatch_gone_is_always_retryable() {
	let gone = || tag_dead_connection(DeadConnection::BeforeSend, failed());
	assert_pauses(gone, Retried, &AT_ONCE, &AT_ONCE).await;
}

/// A connection that died while or after the request was written (`IncompleteMessage`, a reset)
/// leaves open whether it was processed: only a request that can be sent a second time is sent
/// again, at once, as the next connection usually works.
#[tokio::test(start_paused = true)]
async fn a_connection_dead_after_the_send_is_retried_only_for_a_replay_safe_request() {
	let died = || tag_dead_connection(DeadConnection::AfterSend, failed());
	assert_pauses(died, Retried, &AT_ONCE, &NEVER).await;
}

/// A lost transport: natively the network gone under a request already written, over fetch a
/// rejected `fetch()`, which is a request error with no status and no word on whether the
/// request was sent. A chunk of a transfer waits it out on the transport schedule; any other
/// request that can be sent a second time is sent twice more at once, so that it fails without
/// a pause when the network is what is gone; one that cannot is not sent again.
#[tokio::test(start_paused = true)]
async fn a_lost_transport_is_waited_out_only_for_a_chunk_of_a_transfer() {
	let network_gone = || tag_dead_connection(DeadConnection::NetworkGone, failed());
	assert_pauses(network_gone, Retried, &TWICE_AT_ONCE, &NEVER).await;
	let rejected_fetch = || tag_fetch_failure(None, false, true, false, failed());
	assert_pauses(rejected_fetch, Retried, &TWICE_AT_ONCE, &NEVER).await;
}

/// A fetch that timed out fails fast like its native counterparts, but for a chunk of a
/// transfer, which goes on within its budget on another host. One that could not be built
/// fails for every request.
#[tokio::test(start_paused = true)]
async fn a_fetch_timeout_is_final_but_for_a_chunk_and_a_fetch_builder_error_for_all() {
	let timeout = || tag_fetch_failure(None, false, true, true, failed());
	assert_pauses(timeout, Retried, &NEVER, &NEVER).await;
	let builder = || tag_fetch_failure(None, true, false, false, failed());
	assert_pauses(builder, Final, &NEVER, &NEVER).await;
}

/// The gateway's `internal_error` answer asks for the request again, whatever the request; any
/// other error answer is final.
#[tokio::test(start_paused = true)]
async fn an_internal_error_answer_is_sent_again_whatever_the_request() {
	let answer = |code: &'static str| {
		move || {
			response_error_into_retry(ResponseError::ApiError {
				message: None,
				code: Some(code.into()),
			})
		}
	};
	assert_pauses(answer("internal_error"), Retried, &AT_ONCE, &AT_ONCE).await;
	assert_pauses(answer("folder_not_found"), Final, &NEVER, &NEVER).await;
}

/// A connect that failed sent nothing, so every request tries again on the connect class's
/// pauses, but a chunk of a transfer, which waits the outage out within its budget. Every other
/// request gives up after the 1.4s it always took a device without a network to hear so: a
/// lock Acquire among them, and the two requests that register an upload, which their callers
/// send again themselves, under a lock confirmed anew.
#[tokio::test(start_paused = true)]
async fn only_a_chunk_of_a_transfer_waits_a_failed_connect_out() {
	let refused = || RetryError::RetryAfterBackoff(failed());
	assert_pauses(refused, Retried, &CONNECT_PAUSES, &CONNECT_PAUSES).await;
	assert_eq!(
		CONNECT_PAUSES.iter().sum::<Duration>(),
		Duration::from_millis(1400)
	);
}

/// A chunk sent again goes to another host of its kind, with the rest of its URL unchanged; any
/// other request keeps its host.
#[test]
fn a_chunk_is_sent_again_to_another_host_of_its_kind() {
	use super::retry::Replayable;

	for mut chunk in chunks() {
		let before = chunk.url.clone();
		let kind = before
			.host_str()
			.unwrap()
			.split('.')
			.next()
			.unwrap()
			.to_owned();
		let next = chunk.rotate_host().unwrap();
		assert_eq!(chunk.url.host_str(), Some(next));
		assert_ne!(chunk.url.host_str(), before.host_str());
		assert!(next.starts_with(&format!("{kind}.")));
		assert_eq!(chunk.url.path(), before.path());
		assert_eq!(chunk.url.query(), before.query());
	}
	for mut request in replay_safe() {
		let before = request.url.clone();
		assert_eq!(request.rotate_host(), None);
		assert_eq!(request.url, before);
	}
}

#[derive(Debug)]
struct Layered {
	msg: &'static str,
	source: Option<Box<Layered>>,
}

impl std::fmt::Display for Layered {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.msg)
	}
}

impl std::error::Error for Layered {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		self.source
			.as_ref()
			.map(|s| s.as_ref() as &(dyn std::error::Error + 'static))
	}
}

/// Mirrors the reqwest → hyper-util → hyper layering: the `DispatchGone` marker is only on the
/// innermost error, so the walk must descend the whole `source` chain.
#[test]
fn matches_needle_deep_in_the_source_chain() {
	let err = Layered {
		msg: "error sending request for url (https://example/v3/dir/create)",
		source: Some(Box::new(Layered {
			msg: "client error (SendRequest)",
			source: Some(Box::new(Layered {
				msg: "dispatch task is gone",
				source: None,
			})),
		})),
	};
	assert!(error_chain_mentions(
		&err,
		&["dispatch task is gone", "runtime dropped the dispatch task"]
	));
	assert!(!error_chain_mentions(&err, &["connection refused"]));
}

/// The kinds that mark a connection dead during the request, found directly and
/// below an outer error the way hyper nests the socket error. `AddrNotAvailable` is the
/// EADDRNOTAVAIL the macOS runners' lock polls failed with; `TimedOut` stays out so a stalled
/// host keeps failing fast.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[test]
fn dead_connection_kinds_are_found_through_the_chain() {
	#[derive(Debug)]
	struct Outer(io::Error);

	impl std::fmt::Display for Outer {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			f.write_str("client error (SendRequest)")
		}
	}

	impl std::error::Error for Outer {
		fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
			Some(&self.0)
		}
	}

	for kind in [
		io::ErrorKind::ConnectionReset,
		io::ErrorKind::BrokenPipe,
		io::ErrorKind::ConnectionAborted,
		io::ErrorKind::NotConnected,
		io::ErrorKind::AddrNotAvailable,
		io::ErrorKind::UnexpectedEof,
	] {
		assert_eq!(
			dead_connection_in_chain(&io::Error::from(kind)).map(io::Error::kind),
			Some(kind),
			"{kind:?} must mark the connection dead"
		);
		assert_eq!(
			dead_connection_in_chain(&Outer(io::Error::from(kind))).map(io::Error::kind),
			Some(kind),
			"{kind:?} must be found below an outer error"
		);
	}
	for kind in [
		io::ErrorKind::TimedOut,
		io::ErrorKind::ConnectionRefused,
		io::ErrorKind::Other,
	] {
		assert!(
			dead_connection_in_chain(&io::Error::from(kind)).is_none(),
			"{kind:?} must not mark the connection dead"
		);
	}
}

/// The kinds that say the network itself went away, found directly and below an outer error.
/// They are no dead connection: the next one would fare no better until the network is back.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[test]
fn network_gone_kinds_are_found_through_the_chain() {
	#[derive(Debug)]
	struct Outer(io::Error);

	impl std::fmt::Display for Outer {
		fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
			f.write_str("client error (SendRequest)")
		}
	}

	impl std::error::Error for Outer {
		fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
			Some(&self.0)
		}
	}

	for kind in [
		io::ErrorKind::NetworkDown,
		io::ErrorKind::HostUnreachable,
		io::ErrorKind::NetworkUnreachable,
	] {
		assert!(network_gone_in_chain(&io::Error::from(kind)), "{kind:?}");
		assert!(
			network_gone_in_chain(&Outer(io::Error::from(kind))),
			"{kind:?} must be found below an outer error"
		);
		assert!(
			dead_connection_in_chain(&io::Error::from(kind)).is_none(),
			"{kind:?} must not mark the connection dead"
		);
	}
	for kind in [
		io::ErrorKind::ConnectionReset,
		io::ErrorKind::ConnectionRefused,
		io::ErrorKind::TimedOut,
		io::ErrorKind::Other,
	] {
		assert!(!network_gone_in_chain(&io::Error::from(kind)), "{kind:?}");
	}
}
