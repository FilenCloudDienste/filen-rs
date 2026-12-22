use std::{
	borrow::Cow,
	fmt::Debug,
	io,
	num::{NonZeroU32, NonZeroUsize},
	sync::{Arc, RwLock, atomic::AtomicU64},
	time::Duration,
};

use bytes::Bytes;
use filen_macros::js_type;
use filen_types::auth::APIKey;
use microthumb::{APP_PROCESS_MEM_BUDGET, ThumbSpec};
use reqwest::{
	IntoUrl, RequestBuilder,
	header::{HeaderName, HeaderValue},
};
use serde::{Serialize, de::DeserializeOwned};
use tower::{ServiceBuilder, ServiceExt};

#[cfg(any(
	not(all(target_family = "wasm", target_os = "unknown")),
	feature = "wasm-full"
))]
use crate::socket::LockTransportSlot;
use crate::{
	Error,
	auth::{
		Client,
		http::{
			auth::AuthLayer,
			batch::{Batcher, BulkRoute, Lane, Reply, Split, UndecodedReply},
		},
		unauth::UnauthClient,
	},
	consts::{FULL_CHUNK_BYTES, gateway_url},
	sync::lock::{LeaseTermsSlot, LockBoard, LockListenerSlot, LockPayload, PendingReleases},
	thumbnail::{MAX_THUMBNAIL_SOURCE_BYTES, REMOTE_SOURCE_RESIDENT_BYTES},
	util::{MaybeSend, MaybeSendSync, MaybeSendSyncRefFn},
};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use bandwidth_limit::{
	DownloadBandwidthLimiterLayer, UploadBandwidthLimiterLayer, new_download_bandwidth_limiter,
	new_upload_bandwidth_limiter, set_upload_bandwidth_limit,
};

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use crate::fs::file::chunk::Way;

mod answers;
mod auth;
mod bandwidth_limit;
pub(crate) mod batch;
mod class_limit;
mod deserialize;
mod download_body;
mod fetch_timeout;
mod limit;
mod logging;
pub(crate) mod msgpack_stream;
mod replay;
mod resizable;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) mod resolver;
mod retry;
mod serialize;
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
pub(crate) mod test_support;
mod tower_wasm_time;
mod transfer;
mod url_parser;

use crate::schedule::{FileSlots, PrioritySemaphore};
#[cfg(feature = "sync-engine")]
pub(crate) use answers::AnswerMark;
pub(crate) use answers::ServerAnswers;
use class_limit::{RequestClass, RequestLimits};
use deserialize::{Accepted, DeserializeLayer, Json, Msgpack, ResponseSlot, WireFormat};
/// What the bandwidth limit took ahead for a chunk's next use (see
/// [`SharedClientState::pace_chunk`]): given back to the limit in force when the chunk goes
/// unused, its use, a reservation or the chunk dropped before it is settled.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
pub(crate) struct PaidAhead<'a> {
	limiter: &'a limit::RateLimiter,
	kilobytes: limit::Paid,
}

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
impl PaidAhead<'_> {
	/// What was paid, now counted by the use it was paid for.
	fn spent(mut self) -> limit::Paid {
		std::mem::take(&mut self.kilobytes)
	}
}

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
impl Drop for PaidAhead<'_> {
	fn drop(&mut self) {
		self.limiter.give_back(self.kilobytes);
	}
}
use tower_wasm_time::tps_budget::TpsBudget;

impl Client {
	pub(crate) fn get_api_key(&self) -> String {
		self.http_client
			.api_key()
			.read()
			.unwrap()
			.0
			.clone()
			.into_owned()
	}
}

/// Default cap on the TCP/TLS connect phase. Connecting should be fast, so this mainly bounds a
/// host that accepts no connection (SYN black-hole) instead of letting it hang. A host's addresses
/// are tried one after the other within it, each for an even share of it among the addresses of
/// its family, and only as many as leave each at least [`resolver::CONNECT_ATTEMPT_FLOOR`] (see
/// there).
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default read timeout. reqwest applies this as a deadline for the response to *start* (time to
/// first byte) and then as an idle (inter-chunk) timeout once the body is streaming. It must
/// therefore exceed the slowest legitimate time-to-first-byte: a directory listing over a very
/// large folder can take a couple of minutes to begin responding (though it streams quickly once
/// it starts), so this is generous on purpose. Without it a connected-but-silent host hangs a
/// request forever (a non-responding egest host has no HTTP status to classify). Tune via
/// [`ClientConfig::with_read_timeout`] (or `None` to disable) if your largest listings are slower.
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(300);

/// How long a connection may sit idle before TCP probes whether its peer is still there. A
/// request waiting on a slow server is idle too, but the server's kernel answers the probes
/// however long the server takes to respond, so only a peer that is gone (a firewall dropping
/// the packets instead of resetting, a NAT that forgot the mapping, a dead Wi-Fi) fails them.
/// Without probes such a request waits out the whole read timeout.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
/// The pause between two unanswered keepalive probes.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
/// How many unanswered probes close the connection. Windows always sends ten and lets nobody
/// change it.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const TCP_KEEPALIVE_RETRIES: u32 = 3;
/// How long sent data may go unacknowledged before Linux and Android close the connection: what
/// catches a peer that vanished mid-upload, where keepalive probes never start because the
/// connection is not idle.
#[cfg(any(target_os = "android", target_os = "linux"))]
const TCP_USER_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a pooled connection is kept unused. Well below the idle timeouts servers and NATs
/// commonly apply, so a request rarely goes out on a connection the other side already dropped,
/// and an idle connection sends only a couple of probes before it is closed.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest a dead peer goes unnoticed on an idle connection: the wait before the first
/// probe, then one interval per unanswered probe.
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
fn dead_peer_detection() -> Duration {
	let probes = if cfg!(target_os = "windows") {
		10
	} else {
		TCP_KEEPALIVE_RETRIES
	};
	TCP_KEEPALIVE_IDLE + TCP_KEEPALIVE_INTERVAL * probes
}

/// Default batch window ([`ClientConfig::with_batch_window`]). The first call of a burst goes out
/// at once, so a lone call pays nothing for it; only the calls joining a window wait, up to about
/// 6 ms with a 1 ms timer.
const DEFAULT_BATCH_WINDOW: Duration = Duration::from_millis(5);

pub struct ClientConfig {
	concurrency: usize,
	retry_budget: TpsBudget,
	file_io_memory_budget: usize,
	rate_limit_per_sec: NonZeroU32,
	upload_bandwidth_kilobytes_per_sec: Option<NonZeroU32>,
	download_bandwidth_kilobytes_per_sec: Option<NonZeroU32>,
	/// When `Some`, applied live to the global tracing filter via [`crate::obs::set_log_level`]
	/// when the client is built (see [`SharedClientState::new`]). `None` (the default) leaves the
	/// host- or cache-configured verbosity untouched, so a default-config client never reverts it.
	log_level: Option<LogLevel>,
	/// Timeout for the connect phase only. `None` disables it.
	connect_timeout: Option<Duration>,
	/// Idle/time-to-first-byte read timeout (see [`DEFAULT_READ_TIMEOUT`]). `None` disables it.
	read_timeout: Option<Duration>,
	/// Hard ceiling on ONE thumbnail decode's peak allocation, bytes — which microthumb preset
	/// this host decodes under. A host with a jetsam ceiling of its own (the iOS file-provider
	/// extension) sets [`microthumb::DEFAULT_MEM_BUDGET`]; a whole app process or browser tab
	/// affords [`APP_PROCESS_MEM_BUDGET`].
	thumbnail_mem_budget: usize,
	/// How many bytes we will stream for ONE thumbnail. Past it the decode is restricted to
	/// embedded previews (see [`ThumbSpec::allow_full_decode`]), which cost a chunk or two
	/// whatever the file size — so a 200 MB HEIC still gets its `thmb` item. `0` is meaningful:
	/// embedded previews only, never a full decode off the network.
	thumbnail_max_source_bytes: u64,
	/// How many thumbnail decodes may run at once for this client. Decode buffers, not
	/// downloads, are the memory hazard: each one costs up to `thumbnail_mem_budget`. On the web
	/// they run on the page's decode workers, of which there are at most four whatever this
	/// says: past four, decodes wait their turn on a worker. There, as many remote decodes again
	/// may each hold their file's first chunk (1 MiB at most), fetched while they wait for the
	/// gate.
	thumbnail_decode_concurrency: usize,
	/// See [`ClientConfig::with_archive_codec_mem_budget`].
	#[cfg(feature = "archive")]
	pub(crate) archive_codec_mem_budget: u64,
	/// See [`ClientConfig::with_archive_job_concurrency`].
	#[cfg(feature = "archive")]
	pub(crate) archive_job_concurrency: usize,
	/// See [`ClientConfig::with_archive_retained_budget`].
	#[cfg(feature = "archive")]
	pub(crate) archive_retained_budget: u64,
	/// See [`ClientConfig::with_batch_window`].
	batch_window: Duration,
	/// See [`ClientConfig::with_max_concurrent_files`].
	max_concurrent_files: Option<NonZeroUsize>,
}

impl ClientConfig {
	/// How many files upload or download at once, `None` (the default) for no limit. Later ones
	/// wait, and start in the order they were started; a file waiting holds no memory, and one
	/// to or from a path has opened nothing. A
	/// directory transfer counts its files, not itself; a drive job, a zip download, a stream and
	/// a thumbnail take no place. A file whose transfer feeds another file's (a download piped
	/// into an upload) needs a place for each: with the limit full of such pairs' first halves
	/// none moves, so the feeding side of such a pipe runs as an interactive read.
	pub fn with_max_concurrent_files(mut self, max_concurrent_files: Option<NonZeroUsize>) -> Self {
		self.max_concurrent_files = max_concurrent_files;
		self
	}

	/// Memory for one archive job's codec state (a dictionary, window or model). Extracting an
	/// archive whose decoder needs more fails with
	/// [`ErrorKind::ArchiveTooLarge`](crate::ErrorKind::ArchiveTooLarge); compressing into a
	/// format whose encoder needs more is refused up front with
	/// [`ErrorKind::InsufficientMemory`](crate::ErrorKind::InsufficientMemory)
	/// ([`CompressFormat::max_level_within`] finds the highest level that fits).
	///
	/// [`CompressFormat::max_level_within`]: crate::fs::archive::CompressFormat::max_level_within
	#[cfg(feature = "archive")]
	pub fn with_archive_codec_mem_budget(mut self, archive_codec_mem_budget: u64) -> Self {
		self.archive_codec_mem_budget = archive_codec_mem_budget;
		self
	}

	/// How many archive jobs (extracting, compressing) run at once, at least 1; later ones
	/// wait. Ignored on wasm, where one runs at a time per page.
	#[cfg(feature = "archive")]
	pub fn with_archive_job_concurrency(mut self, archive_job_concurrency: usize) -> Self {
		self.archive_job_concurrency = archive_job_concurrency;
		self
	}

	/// Memory archive readers keep between their calls (indexes read, the archive chunks read
	/// last), shared by every reader of the process; the platform's (48 MiB on the web, 64 MiB on
	/// iOS and Android, 128 MiB elsewhere) is the most it can be, and 0 keeps nothing (see
	/// [`ArchiveConfig::retained_budget`](crate::fs::archive::ArchiveConfig::retained_budget)).
	#[cfg(feature = "archive")]
	pub fn with_archive_retained_budget(mut self, archive_retained_budget: u64) -> Self {
		self.archive_retained_budget = archive_retained_budget;
		self
	}

	/// How long calls to a route with a bulk twin wait for others to send with them. The first
	/// call of a burst goes out at once, alone; calls to the same route arriving within the window
	/// after it go out together as one bulk request, each getting the answer its single call would
	/// have got. When the bulk request's response is lost (a dropped connection, a timeout), all
	/// of its calls fail together, with an error naming the bulk endpoint.
	///
	/// 5 ms by default. `Duration::ZERO` turns batching off: every call goes out alone. Values
	/// above one second count as one second.
	pub fn with_batch_window(mut self, batch_window: Duration) -> Self {
		self.batch_window = batch_window;
		self
	}

	/// How many file chunks upload or download at once, at least 1; 16 by default. Later ones
	/// wait.
	///
	/// Every other request (listings, metadata changes, an upload's `done`, sign-in) shares the
	/// same limit with 4 places more that chunk transfers never take, so while fewer than 4 other
	/// such requests are in flight it gets a place at once, even with every transfer place taken.
	/// Past that, places go out in the order they were asked for, chunks included. The client sends
	/// at most this many plus 4 requests at once, and up to 4 drive-lock requests apart from those.
	/// Only the places are kept apart: the request rate limit, and the bandwidth limits where they
	/// are set, apply to these requests and to chunks alike.
	pub fn with_concurrency(mut self, concurrency: usize) -> Self {
		self.concurrency = concurrency;
		self
	}

	pub fn with_retry(mut self, retry_budget: TpsBudget) -> Self {
		self.retry_budget = retry_budget;
		self
	}

	pub fn with_rate(mut self, rate_limit_per_sec: NonZeroU32) -> Self {
		self.rate_limit_per_sec = rate_limit_per_sec;
		self
	}

	pub fn with_upload(mut self, upload_bandwidth_kilobytes_per_sec: Option<NonZeroU32>) -> Self {
		self.upload_bandwidth_kilobytes_per_sec = upload_bandwidth_kilobytes_per_sec;
		self
	}

	pub fn with_download(
		mut self,
		download_bandwidth_kilobytes_per_sec: Option<NonZeroU32>,
	) -> Self {
		self.download_bandwidth_kilobytes_per_sec = download_bandwidth_kilobytes_per_sec;
		self
	}

	pub fn with_log_level(mut self, log_level: LogLevel) -> Self {
		self.log_level = Some(log_level);
		self
	}

	pub fn with_memory_budget(mut self, file_io_memory_budget: usize) -> Self {
		self.file_io_memory_budget = file_io_memory_budget;
		self
	}

	pub fn with_thumbnail_mem_budget(mut self, thumbnail_mem_budget: usize) -> Self {
		self.thumbnail_mem_budget = thumbnail_mem_budget;
		self
	}

	pub fn with_thumbnail_max_source_bytes(mut self, thumbnail_max_source_bytes: u64) -> Self {
		self.thumbnail_max_source_bytes = thumbnail_max_source_bytes;
		self
	}

	pub fn with_thumbnail_decode_concurrency(
		mut self,
		thumbnail_decode_concurrency: usize,
	) -> Self {
		self.thumbnail_decode_concurrency = thumbnail_decode_concurrency;
		self
	}

	pub fn with_connect_timeout(mut self, connect_timeout: Option<Duration>) -> Self {
		self.connect_timeout = connect_timeout;
		self
	}

	pub fn with_read_timeout(mut self, read_timeout: Option<Duration>) -> Self {
		self.read_timeout = read_timeout;
		self
	}

	/// Build the [`reqwest::Client`] backing every request, applying the connect/read timeouts
	/// and the dead-peer detection (TCP keepalive, see [`TCP_KEEPALIVE_IDLE`]), which leaves the
	/// read timeout to slow servers alone. With a connect timeout, a host name resolves to only as
	/// many addresses as leave each connect attempt [`resolver::CONNECT_ATTEMPT_FLOOR`] of it.
	/// On the desktop and mobile targets (`platform_net`) it also builds the websocket's transport, which shares the
	/// client's TLS configuration (see [`crate::platform_net`]).
	///
	/// On wasm the timeouts and the keepalive are not set — reqwest's fetch-based client exposes
	/// no socket knobs; the browser governs those instead, and every request gets the timeouts of
	/// `fetch_timeout` in their place.
	pub(crate) fn build_http(&self) -> Result<HttpClients, Error> {
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			#[cfg(platform_net)]
			let tls = crate::platform_net::client_tls()?;
			let build = |read_timeout| {
				let builder = self.reqwest_builder(resolver::SystemLookup, read_timeout);
				#[cfg(platform_net)]
				let builder = match &tls {
					Some(tls) => builder.use_preconfigured_tls(tls.clone()),
					None => builder,
				};
				builder.build().map_err(Error::from)
			};
			Ok(HttpClients {
				reqwest: build(self.read_timeout)?,
				// reqwest's read timeout counts from the request's start, which would cut a slow
				// upload short: a transfer's timers are the SDK's own (see `transfer`)
				transfer: build(None)?,
				#[cfg(platform_net)]
				socket_transport: Arc::new(crate::platform_net::SocketTransport::new(
					tls,
					self.connect_timeout,
				)),
			})
		}
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		{
			let _ = (self.connect_timeout, self.read_timeout);
			let reqwest = reqwest::Client::new();
			Ok(HttpClients {
				transfer: reqwest.clone(),
				reqwest,
			})
		}
	}

	/// The native [`reqwest::ClientBuilder`] [`build_http`](Self::build_http) starts from, its
	/// host names resolved by `lookup`, before the TLS configuration, with `read_timeout`.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	fn reqwest_builder(
		&self,
		lookup: impl resolver::Lookup,
		read_timeout: Option<Duration>,
	) -> reqwest::ClientBuilder {
		let mut builder = reqwest::Client::builder()
			.tcp_keepalive(TCP_KEEPALIVE_IDLE)
			.tcp_keepalive_interval(TCP_KEEPALIVE_INTERVAL)
			.tcp_keepalive_retries(TCP_KEEPALIVE_RETRIES)
			.pool_idle_timeout(POOL_IDLE_TIMEOUT);
		#[cfg(any(target_os = "android", target_os = "linux"))]
		{
			builder = builder.tcp_user_timeout(TCP_USER_TIMEOUT);
		}
		if let Some(connect_timeout) = self.connect_timeout {
			// Without a connect timeout reqwest's own resolver stays: no attempt is cut short.
			builder = builder
				.connect_timeout(connect_timeout)
				.dns_resolver(Arc::new(resolver::CappedResolver::new(
					lookup,
					Some(connect_timeout),
				)));
		}
		if let Some(read_timeout) = read_timeout {
			builder = builder.read_timeout(read_timeout);
		}
		builder
	}

	/// The [`reqwest::Client`] [`build_http`](Self::build_http) builds.
	#[cfg(test)]
	pub(crate) fn build_reqwest_client(&self) -> Result<reqwest::Client, Error> {
		self.build_http().map(|http| http.reqwest)
	}
}

/// What [`ClientConfig::build_http`] builds once per client.
pub(crate) struct HttpClients {
	pub(crate) reqwest: reqwest::Client,
	/// What chunks of a transfer go out on: natively without a read timeout, over fetch the
	/// same client.
	pub(crate) transfer: reqwest::Client,
	#[cfg(platform_net)]
	pub(crate) socket_transport: Arc<crate::platform_net::SocketTransport>,
}

impl Default for ClientConfig {
	fn default() -> Self {
		Self {
			concurrency: 16,
			retry_budget: TpsBudget::default(),
			rate_limit_per_sec: NonZeroU32::new(64).unwrap(),
			upload_bandwidth_kilobytes_per_sec: None,
			download_bandwidth_kilobytes_per_sec: None,
			log_level: None,
			connect_timeout: Some(DEFAULT_CONNECT_TIMEOUT),
			read_timeout: Some(DEFAULT_READ_TIMEOUT),
			// NOT the safe 12 MiB preset, and deliberately NOT cfg'd on iOS the way
			// `file_io_memory_budget` below is: on iOS the same binary serves both the file-provider
			// extension and the app, so an iOS cfg would starve the app to protect the extension.
			// The only memory-capped host is the extension, and it sets its own budget explicitly.
			// Every existing caller of the FFI path decodes under 64 MiB today, so this default
			// preserves that byte for byte.
			thumbnail_mem_budget: APP_PROCESS_MEM_BUDGET,
			thumbnail_max_source_bytes: MAX_THUMBNAIL_SOURCE_BYTES,
			thumbnail_decode_concurrency: 2,
			#[cfg(feature = "archive")]
			archive_codec_mem_budget: crate::fs::archive::config::CODEC_MEM_BUDGET,
			#[cfg(feature = "archive")]
			archive_job_concurrency: crate::fs::archive::config::JOB_CONCURRENCY,
			#[cfg(feature = "archive")]
			archive_retained_budget: crate::fs::archive::config::RETAINED_BUDGET,
			batch_window: DEFAULT_BATCH_WINDOW,
			max_concurrent_files: None,
			file_io_memory_budget: {
				#[cfg(not(target_os = "ios"))]
				{
					// 16 full Chunks
					FULL_CHUNK_BYTES * 16
				}
				#[cfg(target_os = "ios")]
				{
					// 8 full Chunks (lower than other targets for the tighter iOS memory limits)
					FULL_CHUNK_BYTES * 8
				}
			},
		}
	}
}

#[derive(Default)]
#[js_type(import, wasm_all, napi)]
pub enum LogLevel {
	Off,
	Error,
	Warn,
	#[default]
	Info,
	Debug,
	Trace,
}

#[cfg(any(
	feature = "uniffi",
	feature = "napi",
	all(target_family = "wasm", target_os = "unknown")
))]
#[js_type(import, no_ser, wasm_all, napi)]
pub struct JsClientConfig {
	/// How many file chunks upload or download at once, later ones waiting; 16 when not set (null
	/// or undefined), at least 1 (0 counts as 1). Other requests (listings, changes) have 4 places
	/// more that chunks never take, so they go out while files transfer.
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	pub concurrency: Option<u32>,
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	pub rate_limit_per_sec: Option<u32>,
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	pub upload_bandwidth_kilobytes_per_sec: Option<u32>,
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	pub download_bandwidth_kilobytes_per_sec: Option<u32>,
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	pub log_level: Option<LogLevel>,
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	pub file_io_memory_budget: Option<u64>,
	// The fields from here on carry `uniffi(default = None)` where the fields above do not: a
	// bare new field on a `uniffi::Record` changes the generated Kotlin/Swift constructor arity,
	// so every existing caller would stop compiling.
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub thumbnail_mem_budget: Option<u64>,
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub thumbnail_max_source_bytes: Option<u64>,
	/// How many thumbnail decodes run at once for this client, later ones waiting; 2 when left
	/// out, at least 1. On the web they share the page's decode workers, at most four.
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub thumbnail_decode_concurrency: Option<u32>,
	/// Memory for one archive job's codec state, in bytes, the platform's when left out (128 MiB
	/// on iOS and the web, 192 MiB on Android, 256 MiB elsewhere; never below 16 MiB).
	/// Extracting an archive whose decoder needs more fails with `ArchiveTooLarge`; compressing
	/// into a format whose encoder needs more is refused with `InsufficientMemory`
	/// (`archiveMaxLevel` finds the highest level that fits, `archiveCodecMemBudget` reads the
	/// budget in effect).
	#[cfg(feature = "archive")]
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub archive_codec_mem_budget: Option<u64>,
	/// How many archive jobs (extracting, listing, compressing) run at once, later ones waiting;
	/// the platform's when left out (1 on mobile, 2 elsewhere; at least 1). Ignored on the web,
	/// where one runs at a time per page.
	#[cfg(feature = "archive")]
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub archive_job_concurrency: Option<u32>,
	/// Memory archive readers keep between their calls (indexes read, the archive chunks read
	/// last), in bytes, shared by every reader of the process; the platform's when left out, and
	/// at most that (48 MiB on the web, 64 MiB on iOS and Android, 128 MiB elsewhere). 0 keeps
	/// nothing: every call reads the archive's index again.
	#[cfg(feature = "archive")]
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub archive_retained_budget: Option<u64>,
	/// How long calls to a route with a bulk twin wait for others to send with them as one bulk
	/// request, in milliseconds; the first call of a burst goes out at once. 5 when left out; 0
	/// turns batching off (every call alone); at most 1000.
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub batch_window_ms: Option<u32>,
	/// How many files upload or download at once, later ones waiting in the order they started;
	/// no limit when left out or 0. A directory transfer counts its files; drive jobs, zip
	/// downloads, streams, thumbnails and interactive downloads take no place.
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), serde(default))]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub max_concurrent_files: Option<u32>,
}

#[cfg(any(
	feature = "uniffi",
	feature = "napi",
	all(target_family = "wasm", target_os = "unknown")
))]
impl From<JsClientConfig> for ClientConfig {
	fn from(value: JsClientConfig) -> Self {
		let mut config = ClientConfig::default();
		if let Some(concurrency) = value.concurrency {
			// A zero-permit concurrency limiter makes every request await its permit forever; treat
			// 0 (a natural "unlimited" assumption from FFI callers) as a floor of 1.
			config = config.with_concurrency((concurrency as usize).max(1));
		}
		if let Some(rate_limit_per_sec) = value.rate_limit_per_sec
			&& let Some(nz) = NonZeroU32::new(rate_limit_per_sec)
		{
			config = config.with_rate(nz);
		}
		if let Some(upload_kbps) = value.upload_bandwidth_kilobytes_per_sec
			&& let Some(nz) = NonZeroU32::new(upload_kbps)
		{
			config = config.with_upload(Some(nz));
		}
		if let Some(download_kbps) = value.download_bandwidth_kilobytes_per_sec
			&& let Some(nz) = NonZeroU32::new(download_kbps)
		{
			config = config.with_download(Some(nz));
		}
		if let Some(log_level) = value.log_level {
			config = config.with_log_level(log_level);
		}
		if let Some(file_io_memory_budget) = value.file_io_memory_budget {
			// The ceiling tokio's semaphores have (usize::MAX >> 3), kept as the budget's ceiling
			// so a budget means the same on every platform.
			let budget = usize::try_from(file_io_memory_budget)
				.unwrap_or(usize::MAX)
				.min(tokio::sync::Semaphore::MAX_PERMITS);
			config = config.with_memory_budget(budget);
		}
		if let Some(thumbnail_mem_budget) = value.thumbnail_mem_budget {
			// The remote path subtracts the chunk source's two resident slots from the budget, so
			// anything at or below that leaves the decode nothing (saturating to 0) and refuses
			// every image. Floor at twice the subtraction so a decode always has room left.
			let budget = usize::try_from(thumbnail_mem_budget)
				.unwrap_or(usize::MAX)
				.max(2 * REMOTE_SOURCE_RESIDENT_BYTES);
			config = config.with_thumbnail_mem_budget(budget);
		}
		if let Some(thumbnail_max_source_bytes) = value.thumbnail_max_source_bytes {
			// No floor: 0 is a meaningful setting, not a mistake — it means "embedded previews
			// only, never stream a file for a thumbnail".
			config = config.with_thumbnail_max_source_bytes(thumbnail_max_source_bytes);
		}
		if let Some(thumbnail_decode_concurrency) = value.thumbnail_decode_concurrency {
			// A zero-permit gate parks every decode forever; treat 0 (a natural "unlimited"
			// assumption from FFI callers) as a floor of 1.
			config = config
				.with_thumbnail_decode_concurrency((thumbnail_decode_concurrency as usize).max(1));
		}
		// no clamping here: ArchiveConfig clamps both to their range
		#[cfg(feature = "archive")]
		{
			if let Some(budget) = value.archive_codec_mem_budget {
				config = config.with_archive_codec_mem_budget(budget);
			}
			if let Some(concurrency) = value.archive_job_concurrency {
				config = config.with_archive_job_concurrency(concurrency as usize);
			}
			if let Some(budget) = value.archive_retained_budget {
				config = config.with_archive_retained_budget(budget);
			}
		}
		if let Some(ms) = value.batch_window_ms {
			config = config.with_batch_window(Duration::from_millis(u64::from(ms)));
		}
		if let Some(max) = value.max_concurrent_files {
			config = config.with_max_concurrent_files(max_concurrent_files(max));
		}
		config
	}
}

/// A files-at-once limit as the bindings take it: 0 for no limit.
#[cfg(any(
	feature = "uniffi",
	feature = "napi",
	all(target_family = "wasm", target_os = "unknown")
))]
pub(crate) fn max_concurrent_files(max: u32) -> Option<NonZeroUsize> {
	NonZeroUsize::new(usize::try_from(max).unwrap_or(usize::MAX))
}

/// The thumbnail policy this client decodes under, plus the gate that bounds how many decodes
/// run at once.
///
/// Lives here rather than in `thumbnail.rs` because it is built from [`ClientConfig`] and owned by
/// [`SharedClientState`], exactly like the file-IO memory budget next to it.
///
/// **The gate is per-client-lineage, not process-wide.** `SharedClientState` is cloned by `Arc`
/// through `UnauthClient::from_stringified`, so every client descended from one `UnauthClient`
/// shares one gate. In the mobile cache that is one client at a time and equivalent to the old
/// file-level `static`, except transiently during an auth swap where two states could briefly
/// overlap and admit `2 * concurrency` decodes. At 12 MiB each that is survivable.
#[derive(Clone)]
pub struct ThumbnailConfig {
	/// See [`ClientConfig::with_thumbnail_mem_budget`].
	pub mem_budget: usize,
	/// See [`ClientConfig::with_thumbnail_max_source_bytes`].
	pub max_source_bytes: u64,
	/// `Arc` rather than a plain `Semaphore` (as [`crate::auth::Client::open_file_semaphore`] is)
	/// so a permit can be `acquire_owned`ed and MOVED INTO the blocking decode closure — see
	/// [`decode_permit`](Self::decode_permit).
	gate: Arc<tokio::sync::Semaphore>,
	/// How many decodes the gate admits at once.
	#[cfg(any(
		all(target_family = "wasm", target_os = "unknown", feature = "wasm-full"),
		test
	))]
	concurrency: usize,
	/// Places for drivers that fetch ahead while they wait for the gate, as many as it admits
	/// decodes: see [`decode_permit_prefetching`](Self::decode_permit_prefetching). `Arc` so
	/// clones share it, as they share the gate.
	#[cfg(any(
		all(target_family = "wasm", target_os = "unknown", feature = "wasm-full"),
		test
	))]
	prefetching: Arc<tokio::sync::Semaphore>,
}

impl ThumbnailConfig {
	fn new(config: &ClientConfig) -> Self {
		// A zero-permit gate parks every decode forever; floor it here so no FFI or builder
		// path can produce one. tokio's Semaphore panics above MAX_PERMITS, which a 32-bit
		// `usize` (wasm32) puts within reach of a plausible config typo, so clamp there too.
		// Both ends belong here rather than at the call sites: every construction path
		// (default, builder, `From<JsClientConfig>`) converges on this one constructor.
		let concurrency = config
			.thumbnail_decode_concurrency
			.clamp(1, tokio::sync::Semaphore::MAX_PERMITS);
		Self {
			mem_budget: config.thumbnail_mem_budget,
			max_source_bytes: config.thumbnail_max_source_bytes,
			gate: Arc::new(tokio::sync::Semaphore::new(concurrency)),
			#[cfg(any(
				all(target_family = "wasm", target_os = "unknown", feature = "wasm-full"),
				test
			))]
			concurrency,
			#[cfg(any(
				all(target_family = "wasm", target_os = "unknown", feature = "wasm-full"),
				test
			))]
			prefetching: Arc::new(tokio::sync::Semaphore::new(concurrency)),
		}
	}

	/// How many decodes the gate admits at once: on the web, how many of the page's decode
	/// workers this client's jobs may spread over.
	#[cfg(any(
		all(target_family = "wasm", target_os = "unknown", feature = "wasm-full"),
		test
	))]
	pub(crate) fn decode_concurrency(&self) -> usize {
		self.concurrency
	}

	/// Spec for bytes that are already local: the whole budget, and a full decode is free.
	///
	/// "Local" means a source the pipeline reads through without holding it — a file on disk. A
	/// source the caller had to materialise in memory first is [`spec_in_memory`](Self::spec_in_memory).
	pub fn spec_local(&self, target_width: u32, target_height: u32) -> ThumbSpec {
		ThumbSpec::new(target_width, target_height, self.mem_budget)
	}

	/// Spec for a source the caller buffered in full — an upload stream on wasm, where the picker's
	/// bytes cannot be re-read and have to be held.
	///
	/// The same correction [`spec_remote`](Self::spec_remote) makes for its two chunk slots, for a
	/// source orders of magnitude larger: the buffer stays resident for the whole decode and the
	/// pipeline's own accounting cannot see it, so it comes off the budget. Without this one decode
	/// costs the buffer PLUS the whole budget, and on wasm neither half is ever returned to the
	/// host.
	pub fn spec_in_memory(
		&self,
		target_width: u32,
		target_height: u32,
		source_len: usize,
	) -> ThumbSpec {
		ThumbSpec::new(
			target_width,
			target_height,
			self.mem_budget.saturating_sub(source_len),
		)
	}

	/// Spec for a file streamed over the network through a `RemoteChunkSource`.
	///
	/// Two corrections the callers used to copy-paste: the source's two resident chunk slots live
	/// outside the pipeline's own accounting, so they come off the budget; and past
	/// [`max_source_bytes`](Self::max_source_bytes) only the embedded-preview probe is worth the
	/// bytes.
	pub fn spec_remote(&self, target_width: u32, target_height: u32, file_size: u64) -> ThumbSpec {
		ThumbSpec {
			target_width,
			target_height,
			mem_budget: self.mem_budget.saturating_sub(REMOTE_SOURCE_RESIDENT_BYTES),
			allow_full_decode: file_size <= self.max_source_bytes,
		}
	}

	/// Waits for a decode slot. Acquire this BEFORE spawning the blocking decode, so parked work
	/// costs a future rather than a blocked pool thread.
	///
	/// Where the permit then lives is per-target, and the two targets want opposite things:
	///
	/// - **native**: MOVE it into the closure. A cancelled caller drops its future while the
	///   detached closure keeps decoding, and a permit released by the dropped future would let
	///   fresh decodes stack on the orphans.
	/// - **wasm**: KEEP it in the driver future. The decode runs on a long-lived worker that
	///   can trap — the build is `panic=abort`, so a trap runs no destructor — and a permit
	///   moved into the job would be leaked for the life of the page; two traps would close a
	///   2-permit gate for good. Holding it costs little there: a client's jobs only spread over
	///   as many of the page's decode workers as its gate is wide, so an early-released permit
	///   buys a place in a worker's queue rather than any extra concurrency.
	pub async fn decode_permit(&self) -> tokio::sync::OwnedSemaphorePermit {
		self.gate
			.clone()
			.acquire_owned()
			.await
			.expect("the thumbnail decode gate is never closed")
	}

	/// [`decode_permit`](Self::decode_permit) for a remote decode on the web, whose driver
	/// spends a wait for it running `prefetch`: a fetch of what the decode reads first, so its
	/// round trip overlaps the decodes ahead.
	///
	/// A free slot is taken at once, with `None` and `prefetch` never polled: the decode starts
	/// now and fetches for itself. Otherwise the answer comes once both the permit and
	/// `prefetch` are in, with `Some` of what it fetched. As many drivers prefetch at once as
	/// the gate admits decodes, the ones behind them waiting before fetching anything, so
	/// waiting drivers hold at most that many prefetches between them. Dropped, the wait gives
	/// its place up and drops `prefetch` with whatever it held.
	#[cfg(any(
		all(target_family = "wasm", target_os = "unknown", feature = "wasm-full"),
		test
	))]
	pub(crate) async fn decode_permit_prefetching<P: Future>(
		&self,
		prefetch: P,
	) -> (tokio::sync::OwnedSemaphorePermit, Option<P::Output>) {
		// Only a slot nobody is queued for: a released permit goes straight to a waiter, so this
		// never jumps the queue.
		if let Ok(permit) = Arc::clone(&self.gate).try_acquire_owned() {
			return (permit, None);
		}
		let _place = self
			.prefetching
			.acquire()
			.await
			.expect("the thumbnail prefetch gate is never closed");
		let (permit, prefetched) = futures::join!(self.decode_permit(), prefetch);
		(permit, Some(prefetched))
	}
}

/// The longest batch window ([`ClientConfig::with_batch_window`]): a longer one only delays its
/// callers, and the cap keeps a window's deadline (`Instant + window`) from overflowing.
const MAX_BATCH_WINDOW: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct SharedClientState {
	/// The concurrency limits every request is sent under, by [`RequestClass`]. `Arc`: every
	/// client sharing this state sends under the same limits, and a resize reaches them all.
	limits: Arc<RequestLimits>,
	retry: retry::RetryMapLayer,
	rate_limiter: limit::GlobalRateLimitLayer,
	upload_limiter: limit::RateLimiter,
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	download_limiter: DownloadBandwidthLimiterLayer,
	/// On the web, where chunks are paced whole (see [`bandwidth_limit`]).
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	download_limiter: limit::RateLimiter,
	/// How long a response body may go quiet ([`ClientConfig::with_read_timeout`]): what bounds a
	/// transfer's body, whose client has no read timeout (see [`transfer`]).
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	read_timeout: Option<Duration>,
	/// The upload limit as last set, kilobytes per second, `0` for none: what a chunk upload's
	/// response deadline is measured against when it is slower than the floor.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	upload_kbps: Arc<std::sync::atomic::AtomicU32>,
	/// Whether a chunk of a transfer waits for its answer as any other request: for a test on
	/// the paused clock against a scripted server, which answers in real time while a deadline
	/// passes at once.
	#[cfg(test)]
	pub(crate) untimed_transfers: bool,
	/// Whether a file's chunks wait for the bandwidth limit whole, as on the web: for a test of
	/// that pacing on the native clock.
	#[cfg(test)]
	pub(crate) paces_whole_chunks: bool,
	/// The file-IO memory budget, in bytes: one permit per byte, served oldest transfer first. Its
	/// size is the total budget, which a stream sizes its read-ahead against. `Arc`: every client
	/// sharing this state shares the budget, and a resize reaches them all.
	memory: Arc<PrioritySemaphore>,
	/// How many files move at once (see [`ClientConfig::with_max_concurrent_files`]). `Arc`: every
	/// client sharing this state shares the slots, and a change reaches them all.
	files: Arc<FileSlots>,
	thumbnails: ThumbnailConfig,
	#[cfg(feature = "archive")]
	archives: crate::fs::archive::ArchiveConfig,
	/// See [`ClientConfig::with_batch_window`], at most [`MAX_BATCH_WINDOW`].
	batch_window: Duration,
	/// The servers this client heard back from (see [`ServerAnswers`]), shared by every client
	/// cloned from it.
	answers: Arc<ServerAnswers>,
	/// What this client's chunk uploads took to be answered of late, shared by every client cloned
	/// from it: what cuts the wait of one that gets no response (see [`transfer::UploadPace`]).
	upload_pace: Arc<transfer::UploadPace>,
	/// How many times this client's socket has connected, shared by every client cloned from it:
	/// counted before any listener hears of the connection (see
	/// `ConnectedListenerManager::into_connected`).
	#[cfg_attr(
		all(
			target_family = "wasm",
			target_os = "unknown",
			not(feature = "wasm-full")
		),
		allow(dead_code)
	)]
	socket_connections: Arc<AtomicU64>,
}

impl SharedClientState {
	pub(crate) fn new(config: ClientConfig) -> Result<Self, Error> {
		check_memory_budget(config.file_io_memory_budget)?;

		// Built before `config.log_level` is moved out below.
		let thumbnails = ThumbnailConfig::new(&config);
		#[cfg(feature = "archive")]
		let archives = crate::fs::archive::ArchiveConfig::new(&config);

		// Apply this client's level to the (host- or SDK-installed) global tracing filter only if
		// one was explicitly set. A default-config client leaves this `None` so routine client
		// construction never reverts the host's or cache's configured verbosity (or a runtime
		// `set_log_level`). No-op anyway if logging has not been initialised yet.
		//
		// The service-worker build (wasm without `wasm-full`) never installs the subscriber, since
		// only `js::wasm::main_js` calls `obs::try_init` there, so the call would always be that
		// no-op. Leaving it out keeps the filter and its directive parser out of that binary. A
		// logger installed there would first need this call back.
		#[cfg(not(all(
			target_family = "wasm",
			target_os = "unknown",
			not(feature = "wasm-full")
		)))]
		if let Some(log_level) = config.log_level {
			crate::obs::set_log_level(log_level);
		}

		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		let upload_limiter = {
			if let Some(upload_kbps) = config.upload_bandwidth_kilobytes_per_sec {
				new_upload_bandwidth_limiter(upload_kbps)?
			} else {
				limit::RateLimiter::default()
			}
		};
		// a whole chunk at a time, so any rate is one the limiter can pace
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		let (upload_limiter, download_limiter) = (
			config
				.upload_bandwidth_kilobytes_per_sec
				.map_or_else(limit::RateLimiter::default, limit::RateLimiter::new),
			config
				.download_bandwidth_kilobytes_per_sec
				.map_or_else(limit::RateLimiter::default, limit::RateLimiter::new),
		);
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		let download_limiter = {
			if let Some(download_kbps) = config.download_bandwidth_kilobytes_per_sec {
				DownloadBandwidthLimiterLayer::new(new_download_bandwidth_limiter(download_kbps))
			} else {
				DownloadBandwidthLimiterLayer::new(limit::RateLimiter::default())
			}
		};

		Ok(Self {
			// clamps the configured concurrency in `transfer_concurrency`, the one place every
			// construction path and `set_concurrency` converge on
			limits: Arc::new(RequestLimits::new(config.concurrency)),
			retry: retry::RetryMapLayer::new(retry::RetryPolicy::new(config.retry_budget)),
			rate_limiter: limit::GlobalRateLimitLayer::new(config.rate_limit_per_sec),
			upload_limiter,
			download_limiter,
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			read_timeout: config.read_timeout,
			#[cfg(test)]
			untimed_transfers: false,
			#[cfg(test)]
			paces_whole_chunks: false,
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			upload_kbps: Arc::new(std::sync::atomic::AtomicU32::new(
				config
					.upload_bandwidth_kilobytes_per_sec
					.map_or(0, NonZeroU32::get),
			)),
			memory: Arc::new(PrioritySemaphore::with_share(
				config.file_io_memory_budget,
				FULL_CHUNK_BYTES,
			)),
			files: Arc::new(FileSlots::new(config.max_concurrent_files)),
			thumbnails,
			#[cfg(feature = "archive")]
			archives,
			batch_window: config.batch_window.min(MAX_BATCH_WINDOW),
			answers: Arc::default(),
			// over fetch a host's uploads share one HTTP/2 connection
			upload_pace: Arc::new(transfer::UploadPace::new(cfg!(all(
				target_family = "wasm",
				target_os = "unknown"
			)))),
			socket_connections: Arc::default(),
		})
	}

	/// How many times this client's socket has connected so far.
	#[cfg_attr(
		all(
			target_family = "wasm",
			target_os = "unknown",
			not(feature = "wasm-full")
		),
		allow(dead_code)
	)]
	pub(crate) fn socket_connections(&self) -> &Arc<AtomicU64> {
		&self.socket_connections
	}

	/// The servers this client heard back from: read only by the sync engine.
	#[cfg(any(feature = "sync-engine", test))]
	pub(crate) fn answers(&self) -> &Arc<ServerAnswers> {
		&self.answers
	}

	/// How long a batched call waits for others; zero when batching is off.
	pub(crate) fn batch_window(&self) -> Duration {
		self.batch_window
	}

	/// On the web, waits for the bandwidth limit of `way` to let a chunk of `bytes` through, ahead
	/// of its use: what it took, which [`settle_chunk`](Self::settle_chunk) counts.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) async fn pace_chunk(&self, way: Way, bytes: u64) -> Option<PaidAhead<'_>> {
		if !self.paces(way) {
			return None;
		}
		let limiter = self.limiter(way);
		Some(PaidAhead {
			limiter,
			kilobytes: limiter.pace(bytes).await,
		})
	}

	/// On the web, settles a chunk of `bytes` used now with what was `paid` for it ahead.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) async fn settle_chunk(&self, way: Way, paid: Option<PaidAhead<'_>>, bytes: u64) {
		let paid = paid.map_or(0, PaidAhead::spent);
		if self.paces(way) {
			self.limiter(way).settle(paid, bytes).await;
		}
	}

	/// On the web, whether a bandwidth limit of `way` is set: what a file's chunks wait for
	/// whole. Natively the bodies are paced as they stream; a test can turn the web's pacing on.
	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	pub(crate) fn paces(&self, way: Way) -> bool {
		#[cfg(test)]
		if !self.paces_whole_chunks {
			return false;
		}
		!self.limiter(way).is_unlimited()
	}

	#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
	fn limiter(&self, way: Way) -> &limit::RateLimiter {
		match way {
			Way::Up => &self.upload_limiter,
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			Way::Down => &self.download_limiter,
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			Way::Down => &self.download_limiter.limiter,
		}
	}

	pub(crate) fn memory_semaphore(&self) -> &Arc<PrioritySemaphore> {
		&self.memory
	}

	/// The slots files move in (see [`ClientConfig::with_max_concurrent_files`]).
	pub(crate) fn file_slots(&self) -> &Arc<FileSlots> {
		&self.files
	}

	/// See [`Client::set_max_concurrent_files`].
	pub(crate) fn set_max_concurrent_files(&self, max: Option<NonZeroUsize>) {
		self.files.set_cap(max);
	}

	pub(crate) fn thumbnails(&self) -> &ThumbnailConfig {
		&self.thumbnails
	}

	#[cfg(feature = "archive")]
	pub(crate) fn archives(&self) -> &crate::fs::archive::ArchiveConfig {
		&self.archives
	}

	/// Total file-IO memory budget in bytes (the semaphore's size, as last set). The HTTP
	/// provider and zip downloads split it between a stream's read-ahead and everything else,
	/// each when it starts.
	pub(crate) fn memory_budget(&self) -> usize {
		self.memory.size()
	}

	/// How many chunk transfers run at once ([`ClientConfig::with_concurrency`], clamped, or as
	/// last set): the width transfer jobs fan out to (`io::dir_download`, the sync engine's apply
	/// window), each when it starts.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	pub(crate) fn max_concurrency(&self) -> usize {
		self.limits.transfer_concurrency()
	}

	/// See [`Client::set_concurrency`].
	pub(crate) fn set_concurrency(&self, concurrency: usize) {
		self.limits.set_concurrency(concurrency);
	}

	/// See [`Client::set_file_io_memory_budget`]. Budgets above `Semaphore::MAX_PERMITS` count as
	/// that, as they do in a `JsClientConfig`, so a budget reads back the same on every path.
	pub(crate) fn set_file_io_memory_budget(&self, budget: usize) -> Result<(), Error> {
		let budget = budget.min(tokio::sync::Semaphore::MAX_PERMITS);
		check_memory_budget(budget)?;
		self.memory.resize(budget);
		Ok(())
	}
}

/// Rejects a file-IO memory budget no transfer could run in.
fn check_memory_budget(budget: usize) -> Result<(), Error> {
	// A budget below one full encrypted chunk can never satisfy `Chunk::reserve`, which takes a
	// chunk's bytes of the memory semaphore at once: it would wait for more than the semaphore
	// will ever hold and hang every upload/download forever. Reject it in *every*
	// build, not only when `http-provider` (with its stricter half-budget rule below) is
	// compiled in.
	if budget < FULL_CHUNK_BYTES {
		return Err(Error::custom(
			crate::ErrorKind::InvalidState,
			format!(
				"file_io_memory_budget ({}) is too small: it must hold at least one chunk \
				 ({} bytes)",
				budget, FULL_CHUNK_BYTES
			),
		));
	}

	// The local HTTP provider caps a single stream's read-ahead window at half the shared
	// memory budget, so one stream can never pin the whole budget and starve a concurrent
	// download. That cap is meaningless if half the budget cannot hold even one chunk, so
	// reject such a configuration rather than silently degrade.
	#[cfg(feature = "http-provider")]
	if budget / 2 < FULL_CHUNK_BYTES {
		return Err(Error::custom(
			crate::ErrorKind::InvalidState,
			format!(
				"file_io_memory_budget ({}) is too small: half of it must hold at least one \
				 chunk ({} bytes)",
				budget, FULL_CHUNK_BYTES
			),
		));
	}
	Ok(())
}

pub struct AuthClient {
	pub(crate) unauthed: UnauthClient,
	api_key: Arc<RwLock<APIKey<'static>>>,
	/// This client's open batch windows: per logged-in client, so one window never mixes two
	/// clients' API keys.
	batcher: Batcher,
	/// The lock requests whose lease nobody holds any more and not yet answered: what a shutdown
	/// waits for before the process may exit (see `Client::settle_lock_releases`).
	pub(crate) pending_lock_releases: PendingReleases,
	/// What the lock requests report the locks they may leave held to (see
	/// `Client::set_lock_listener`).
	pub(crate) lock_listener: LockListenerSlot,
	/// What the socket's lock announcements are checked against: the leases they report, this
	/// client's held leases, and the uuids it released.
	pub(crate) lock_board: LockBoard,
	/// The timings this client's held locks are kept under, tightened by the lease length each
	/// connection of its socket announces.
	pub(crate) lease_terms: LeaseTermsSlot,
	/// Whether the socket can carry lock operations, as the websocket task publishes it. Builds
	/// without a socket (`service-worker`) use HTTP for every lock operation.
	#[cfg(any(
		not(all(target_family = "wasm", target_os = "unknown")),
		feature = "wasm-full"
	))]
	pub(crate) lock_transport: LockTransportSlot,
}

impl std::fmt::Debug for AuthClient {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let api_key = self
			.api_key
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.to_string();
		let hash = blake3::hash(api_key.as_bytes());
		let hex_string = hash.to_hex();
		f.debug_struct("AuthClient")
			.field("api_key", &hex_string)
			.finish()
	}
}

impl PartialEq for AuthClient {
	fn eq(&self, other: &Self) -> bool {
		let self_key = self
			.api_key
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.clone();
		let other_key = other
			.api_key
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.clone();
		self_key == other_key
	}
}

impl Eq for AuthClient {}

/// What one attempt of a request returns to the layer that reads its body: on the web, with the
/// timer that bounds the reads (see `fetch_timeout`).
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) type AttemptResponse = reqwest::Response;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) type AttemptResponse = fetch_timeout::TimedResponse;

/// The `on_failed_attempt` hook of a request whose attempts nobody watches.
fn ignore_failed_attempt(_: &Error) {}

/// Send one attempt of `request`, and note in `answers` the server's answer to it, if it got one
/// (see [`ServerAnswers`]). `answers` is a handle of its own, cloned per attempt, because the
/// authenticated stacks need an attempt's future to outlive the borrow of the client that built
/// it; one count bump beside a network round trip.
async fn execute_request(
	request: RequestBuilder,
	answers: Arc<ServerAnswers>,
	timing: transfer::Timing,
) -> Result<AttemptResponse, retry::RetryError<Error>> {
	let (client, request) = request.build_split();
	let request = request
		.map_err(Error::from)
		.map_err(retry::RetryError::NoRetry)?;
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	let body_len = request
		.body()
		.and_then(reqwest::Body::as_bytes)
		.map_or(0, |body| u64::try_from(body.len()).unwrap_or(u64::MAX));
	// A timeout ends a chunk of a transfer for another attempt, any other request for good. So
	// does the network's return while a chunk still waits for its response.
	let returned = |returned: transfer::NetworkReturned| {
		retry::RetryError::RetryLostTransport(Error::custom_with_source(
			crate::ErrorKind::Reqwest,
			returned,
			None::<&str>,
		))
	};
	let timed_out = |timeout| retry::RetryError::RetryIfTransfer(Error::from(timeout));
	// A chunk's wait, started as it is sent, and where an upload's answer waits for its envelope
	// (see `transfer::PendingAnswer`).
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	let ((response, timer), answered) =
		match timing {
			transfer::Timing::Standard => {
				let mut wait =
					transfer::ResponseDeadline::fixed(fetch_timeout::response_deadline(body_len))
						.start(request.url());
				let response = client.execute(request);
				let response = fetch_timeout::FetchTimer::await_response(&mut wait, None, response)
					.await
					.map_err(timed_out)?;
				(response, None)
			}
			transfer::Timing::Transfer {
				response: deadline,
				net,
				answer,
			} => {
				let mut wait = deadline.start(request.url());
				let response = client.execute(request);
				let response = transfer::unless_returned(
					fetch_timeout::FetchTimer::await_response(&mut wait, Some(net), response),
				)
				.await
				.map_err(returned)?
				.map_err(timed_out)?;
				(response, answer.map(|answer| (wait, answer)))
			}
		};
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	let (response, answered) = match timing {
		transfer::Timing::Standard => (client.execute(request).await, None),
		transfer::Timing::Transfer {
			response: deadline,
			net,
			answer,
			body_idle,
		} => {
			let mut wait = deadline.start(request.url());
			let response = client.execute(request);
			let response =
				transfer::unless_returned(transfer::await_response(&mut wait, &net, response))
					.await
					.map_err(returned)?
					.map_err(timed_out)?
					.map(|response| match body_idle {
						Some(idle) => transfer::bound_body(response, idle, net),
						None => response,
					});
			(response, answer.map(|answer| (wait, answer)))
		}
	};
	let response = response
		.inspect(|resp| answers.note(resp.url(), resp.status()))
		.and_then(|resp| resp.error_for_status())
		.map_err(|e| {
			// Classified before `tag_failed_attempt`, which would otherwise reject it as a
			// request-kind error: this one provably never reached the wire, and it wants a pause
			// rather than the instant re-attempt every other retryable class gets.
			// A rejected certificate is rejected again: a retry would repeat the handshake, and
			// the OS's check with its revocation fetches, for the same answer.
			// A captive portal presents a certificate of its own until the network lets the device
			// through, which a transfer waits out.
			#[cfg(platform_net)]
			if crate::platform_net::rejected_certificate(&e) {
				return retry::RetryError::RetryIfTransfer(Error::from(e));
			}
			if is_pre_send_connect_failure(&e) {
				return retry::RetryError::RetryAfterBackoff(Error::from(e));
			}
			if let Some(io_error) = dead_connection_io_error(&e) {
				// The request's own log line reports only the final error, by Display, so a failure
				// the retry absorbs would otherwise leave no trace of what killed the connection.
				tracing::warn!(
					kind = ?io_error.kind(),
					os_error = ?io_error.raw_os_error(),
					"connection died during the request",
				);
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				let (status, is_request, is_timeout) = (e.status(), e.is_request(), e.is_timeout());
				if is_rejected_fetch(status, is_request, is_timeout) {
					// The request's own log line reports only the final error, so a failure the
					// retry absorbs would otherwise leave no trace. The cause alone: the enclosing
					// request span names the endpoint, and a URL would put the query in the log.
					tracing::warn!(cause = ?std::error::Error::source(&e), "fetch rejected");
				}
				tag_fetch_failure(
					status,
					e.is_builder(),
					is_request,
					is_timeout,
					Error::from(e),
				)
			}
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			match dead_connection(&e) {
				Some(dead) => tag_dead_connection(dead, Error::from(e)),
				// a connect or read timeout: final, but for a chunk of a transfer
				None if e.status().is_none() && e.is_timeout() => {
					retry::RetryError::RetryIfTransfer(Error::from(e))
				}
				None => {
					tag_failed_attempt(e.status(), e.is_builder(), e.is_request(), Error::from(e))
				}
			}
		})?;
	if let Some((wait, answer)) = answered {
		wait.answered(&answer);
	}
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	let response = fetch_timeout::TimedResponse::new(response, timer);
	Ok(response)
}

/// Tags `error`, a failed HTTP attempt, for the retry layer, from what the failure says about the
/// request having been processed. A request that provably was not is sent again whatever it is.
/// One that may have been is sent again only if it can be sent a second time
/// ([`retry::Replayable`], decided by [`replay`]): the retry replays it byte for byte (the
/// serialize layer sits outside the retry layer), and a replay of anything else is exposed. It
/// can create a second item, send a second email, remove what arrived between the two sends, or
/// be answered an error although the first send did it. A new endpoint should answer a repeat
/// as it answered the first, so that it can be listed in [`replay`].
///
/// `status` is `Some` only when the failure is an HTTP error *response* surfaced by
/// [`error_for_status`](reqwest::Response::error_for_status). Gateway API errors arrive as HTTP
/// 200 + `{status:false}` JSON, so they never reach this branch.
/// - 429 (Too Many Requests) refused the request before it was processed: retried for every
///   request.
/// - A 5xx or 408 (Request Timeout) says nothing of how far the request got: retried only for a
///   request that can be sent again.
/// - Any other status is final. A permanent 4xx such as 404 must NOT be retried: the egest/ingest
///   file servers answer a genuinely-missing object with a real `404 Not Found`, and retrying it
///   spins against the retry budget's `reserve` floor — which throttles but never *exhausts* for
///   a single forever-failing request — so above a modest round-trip time the retries never
///   outpace the floor and the call hangs indefinitely. (This is exactly what hung the nightly
///   test job: `download_file_chunk_by_uuid` for a random UUID 404s, was retried forever at the
///   runners' egest RTT, and the binary never finished.)
///
/// When `status` is `None` the failure is a transport error with no HTTP response.
/// - A builder error was never sent and would fail to build again. Any other request error may
///   have been partially sent, and that includes a connect or read timeout, which surfaces as a
///   `Kind::Request` error (`is_request`): neither is retried. A timeout fails fast rather than
///   spend another full timeout on a stalled host.
/// - Anything else tells no more than a connection that died under the request: retried only
///   for a request that can be sent again.
///
/// The transport failures that say more never reach this function: [`execute_request`] tags a
/// connect failure that is *not* a timeout as [`retry::RetryError::RetryAfterBackoff`] first (see
/// [`is_pre_send_connect_failure`]), a connection that died under the request by when it died
/// ([`tag_dead_connection`]), and over fetch a rejected `fetch()` ([`tag_fetch_failure`]). The
/// layers that read the response tag what they find the same way: a body lost or cut short
/// mid-read as a request that may have been processed, the gateway's `internal_error` answer as
/// one to send again.
fn tag_failed_attempt(
	status: Option<reqwest::StatusCode>,
	is_builder: bool,
	is_request: bool,
	error: Error,
) -> retry::RetryError<Error> {
	match status {
		Some(reqwest::StatusCode::TOO_MANY_REQUESTS) => retry::RetryError::Retry(error),
		Some(status) => retry::RetryError::replayable_if(
			status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT,
			error,
		),
		None => retry::RetryError::replayable_if(!(is_builder || is_request), error),
	}
}

/// Tags `error`, an attempt that failed with a connection that died under the request as `dead`
/// says ([`dead_connection`]).
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn tag_dead_connection(dead: DeadConnection, error: Error) -> retry::RetryError<Error> {
	match dead {
		DeadConnection::BeforeSend => retry::RetryError::Retry(error),
		DeadConnection::AfterSend => retry::RetryError::RetryIfReplaySafe(error),
		DeadConnection::NetworkGone => retry::RetryError::RetryLostTransport(error),
	}
}

/// Whether a failed attempt over fetch is a rejected `fetch()` (a connection reset or closed, a
/// network change, a wake from sleep): reqwest reports a request error with no status, and
/// nothing of how far the request got shows through fetch. A timeout is a request error too.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
fn is_rejected_fetch(
	status: Option<reqwest::StatusCode>,
	is_request: bool,
	is_timeout: bool,
) -> bool {
	status.is_none() && is_request && !is_timeout
}

/// [`tag_failed_attempt`] for an attempt over fetch, which adds one class to it: a rejected
/// `fetch()` ([`is_rejected_fetch`]) is a lost transport,
/// [`retry::RetryError::RetryLostTransport`]. A timeout fails fast, as everywhere, but for a chunk
/// of a transfer ([`retry::RetryError::RetryIfTransfer`]).
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
fn tag_fetch_failure(
	status: Option<reqwest::StatusCode>,
	is_builder: bool,
	is_request: bool,
	is_timeout: bool,
	error: Error,
) -> retry::RetryError<Error> {
	if is_rejected_fetch(status, is_request, is_timeout) {
		retry::RetryError::RetryLostTransport(error)
	} else if status.is_none() && is_timeout {
		retry::RetryError::RetryIfTransfer(error)
	} else {
		tag_failed_attempt(status, is_builder, is_request, error)
	}
}

/// Whether `error` is a transport lost under a request with no answer to it: over fetch a
/// rejected `fetch()`, natively a connect that failed or a connection that died under the
/// request. What the retry layer waits out for a chunk of a transfer, for a caller that waits it
/// out itself between sends of its own.
pub(crate) fn is_lost_transport(error: &Error) -> bool {
	error.downcast_ref::<reqwest::Error>().is_some_and(|e| {
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		{
			is_rejected_fetch(e.status(), e.is_request(), e.is_timeout())
		}
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			is_pre_send_connect_failure(e) || dead_connection(e).is_some()
		}
	})
}

/// Whether `status` says the server cannot serve anything for now rather than anything about the
/// request: any 5xx, 408 (Request Timeout) or 429 (Too Many Requests). The statuses that are no
/// answer from the server (see [`ServerAnswers`]); [`tag_failed_attempt`] says which of them an
/// attempt is retried on.
pub(crate) fn is_transient_status(status: reqwest::StatusCode) -> bool {
	status.is_server_error()
		|| status == reqwest::StatusCode::REQUEST_TIMEOUT
		|| status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// `err` followed by its [`source`](std::error::Error::source) chain.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn error_chain<'a>(
	err: &'a (dyn std::error::Error + 'static),
) -> impl Iterator<Item = &'a (dyn std::error::Error + 'static)> {
	std::iter::successors(Some(err), |e| e.source())
}

/// True if any link of `err`'s [`error_chain`] has a `Display` containing one of `needles`. Used
/// to detect a specific lower-layer error that the public error API does not otherwise expose.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn error_chain_mentions(err: &(dyn std::error::Error + 'static), needles: &[&str]) -> bool {
	error_chain(err).any(|e| {
		let msg = e.to_string();
		needles.iter().any(|needle| msg.contains(needle))
	})
}

/// True for hyper's `DispatchGone` (`Kind::User(DispatchGone)`, Display "dispatch task is gone",
/// inner cause "runtime dropped the dispatch task"): the pooled connection's dispatch task was
/// dropped — its tokio runtime went away — BEFORE the request was written to the socket, so the
/// request never reached the server and retrying is safe even for non-idempotent endpoints. This
/// arises when a connection opened on one runtime (e.g. a short-lived cache-worker runtime) is
/// later reused from another — a known reqwest/hyper cross-runtime connection-pool hazard. hyper
/// exposes no predicate for it (`is_canceled()` covers only `Kind::Canceled`; `is_user()` would
/// also match the partially-sent body-write-abort case), so we match its stable `Display` string.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn is_dispatch_gone(err: &reqwest::Error) -> bool {
	error_chain_mentions(
		err,
		&["dispatch task is gone", "runtime dropped the dispatch task"],
	)
}

/// True for hyper's `IncompleteMessage` (Display "connection closed before message completed"): the
/// server closed an idle pooled keep-alive connection that the SDK then reused for the next request
/// — the classic stale-pool race. Like [`is_dispatch_gone`] this surfaces as a request-kind error,
/// but UNLIKE `DispatchGone` (which fails provably *before* the request is written) `IncompleteMessage`
/// surfaces when the *response* read hits EOF, so the server may already have received and processed
/// the request — receipt is genuinely ambiguous (hyperium/hyper#2136). The retry replays only a
/// request that can be sent a second time (see [`tag_failed_attempt`]). reqwest
/// does not re-export hyper's `Error::is_incomplete_message()`, so — like [`is_dispatch_gone`] — we
/// match the stable `Display`.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn is_incomplete_message(err: &reqwest::Error) -> bool {
	error_chain_mentions(err, &["connection closed before message completed"])
}

/// The I/O error that killed a connection once the request was handed to it, while or after it was
/// written, if that is why the attempt failed: reset or aborted by the peer or the local stack, a
/// broken pipe, a vanished local
/// address, or an EOF before the response. hyper-util replays only a request that never left the
/// pool and reqwest only an h2 refusal, so a keep-alive connection that died mid-request failed the
/// call although fresh connections made soon after worked. On the 2026-09-26, 09-28 and 09-29
/// nightlies macOS runners lost pooled connections this way: three lock polls failed with
/// EADDRNOTAVAIL 20-27s after the send, and an egest read on a reused connection failed after ~15s,
/// its errno unlogged. As with [`is_incomplete_message`] receipt is ambiguous; see
/// [`tag_failed_attempt`] for what a replay means. `TimedOut` is deliberately absent: a stalled
/// connection fails fast like every other timeout here. `reqwest::Error::is_connect` exists only
/// off wasm, and the fetch backend surfaces no socket errors, so the class is empty there.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn dead_connection_io_error(err: &reqwest::Error) -> Option<&io::Error> {
	if err.is_connect() {
		return None;
	}
	dead_connection_in_chain(err)
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn dead_connection_io_error(_err: &reqwest::Error) -> Option<&io::Error> {
	None
}

/// How a connection died under a request, as far as the request is concerned.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
#[derive(Debug, PartialEq)]
enum DeadConnection {
	/// Before the request was written ([`is_dispatch_gone`]): it was never sent.
	BeforeSend,
	/// While or after it was written ([`is_incomplete_message`], [`dead_connection_io_error`]):
	/// it may have been processed. The next connection usually works.
	AfterSend,
	/// With the network it ran over, after the connect ([`is_network_gone`]): the request may
	/// have been processed, and nothing connects until the network is back.
	NetworkGone,
}

/// The connection that died under the request, if that is why the attempt failed with `err`.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn dead_connection(err: &reqwest::Error) -> Option<DeadConnection> {
	if is_dispatch_gone(err) {
		Some(DeadConnection::BeforeSend)
	} else if is_incomplete_message(err) || dead_connection_io_error(err).is_some() {
		Some(DeadConnection::AfterSend)
	} else if is_network_gone(err) {
		Some(DeadConnection::NetworkGone)
	} else {
		None
	}
}

/// Whether `err` is a connection that died under the request ([`dead_connection`]). A caller
/// that sees one after the retries ran out, or for a request that is not sent a second time, is
/// looking at the network, not at the request.
#[cfg(feature = "sync-engine")]
pub(crate) fn is_connection_lost(err: &reqwest::Error) -> bool {
	dead_connection(err).is_some()
}

/// The first I/O error in `err`'s [`source`](std::error::Error::source) chain whose kind
/// `is_kind` holds for.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn io_error_in_chain<'a>(
	err: &'a (dyn std::error::Error + 'static),
	is_kind: fn(io::ErrorKind) -> bool,
) -> Option<&'a io::Error> {
	error_chain(err).find_map(|e| {
		e.downcast_ref::<io::Error>()
			.filter(|io_error| is_kind(io_error.kind()))
	})
}

/// The first I/O error in `err`'s [`source`](std::error::Error::source) chain whose kind means the
/// connection is dead: the walk behind [`dead_connection_io_error`], minus its connect-phase guard.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn dead_connection_in_chain<'a>(
	err: &'a (dyn std::error::Error + 'static),
) -> Option<&'a io::Error> {
	io_error_in_chain(err, |kind| {
		matches!(
			kind,
			io::ErrorKind::ConnectionReset
				| io::ErrorKind::BrokenPipe
				| io::ErrorKind::ConnectionAborted
				| io::ErrorKind::NotConnected
				| io::ErrorKind::AddrNotAvailable
				| io::ErrorKind::UnexpectedEof
		)
	})
}

/// Whether `err`'s [`source`](std::error::Error::source) chain holds an I/O error whose kind
/// means the network itself went away: the interface is down, or nothing routes to the host.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn network_gone_in_chain(err: &(dyn std::error::Error + 'static)) -> bool {
	io_error_in_chain(err, |kind| {
		matches!(
			kind,
			io::ErrorKind::NetworkDown
				| io::ErrorKind::HostUnreachable
				| io::ErrorKind::NetworkUnreachable
		)
	})
	.is_some()
}

/// Whether the network went away under a request already on a connection. While connecting it
/// is a connect failure like any other ([`is_pre_send_connect_failure`]), which sent nothing.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn is_network_gone(err: &reqwest::Error) -> bool {
	!err.is_connect() && network_gone_in_chain(err)
}

/// True for a connect failure that is not a timeout: the name did not resolve, or the TCP connect
/// was refused outright. Both fail *before* a single byte of the request reaches the wire, so a
/// retry is safe for the same reason [`is_dispatch_gone`] is — and, unlike the connect/read
/// timeouts this classifier deliberately fails fast on, there is no spent timeout to burn twice: a
/// broken resolver answers in a millisecond. On the 2026-09-17 nightly a macOS runner's resolver
/// went away for ~17ms and three tests panicked on `EAI_NONAME`, each having failed in 1-4ms.
///
/// Excluding `is_timeout` is what keeps a stalled host failing fast; a connect *timeout* reports
/// both, and stays on the old path. `reqwest::Error::is_connect` exists only off wasm, where the
/// fetch backend exposes no connect phase and the class is therefore empty.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
fn is_pre_send_connect_failure(err: &reqwest::Error) -> bool {
	err.is_connect() && !err.is_timeout()
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
fn is_pre_send_connect_failure(_err: &reqwest::Error) -> bool {
	false
}

/// True for a request that failed while its connection was being set up: the name did not
/// resolve, the TCP connect or the proxy tunnel was refused or timed out, or the TLS handshake
/// failed. The request is written only once the connection stands, so not one byte of it reached
/// the server. Wider than [`is_pre_send_connect_failure`], which leaves the connect timeouts out
/// for the retry policy's sake, not because they could have been sent. Off wasm only, like
/// `reqwest::Error::is_connect`: the fetch backend exposes no connect phase, so there a failed
/// request may always have been sent.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn failed_before_sending(err: &reqwest::Error) -> bool {
	err.is_connect()
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) fn failed_before_sending(_err: &reqwest::Error) -> bool {
	false
}

#[cfg(test)]
mod retry_classification_tests;

impl AuthClient {
	pub(crate) fn api_key(&self) -> &Arc<RwLock<APIKey<'static>>> {
		&self.api_key
	}

	pub(crate) fn state(&self) -> &SharedClientState {
		&self.unauthed.state
	}

	pub(crate) async fn set_request_rate_limit(&self, rate_limit_per_second: NonZeroU32) {
		self.unauthed
			.state
			.rate_limiter
			.limiter
			.change_rate_per_sec(Some(rate_limit_per_second))
			.await;
	}

	pub(crate) fn from_unauthed(
		unauthed: UnauthClient,
		api_key: Arc<RwLock<APIKey<'static>>>,
	) -> Self {
		let lease_terms = LeaseTermsSlot::default();
		Self {
			unauthed,
			api_key,
			batcher: Batcher::default(),
			pending_lock_releases: PendingReleases::default(),
			lock_listener: LockListenerSlot::default(),
			lock_board: LockBoard::default(),
			#[cfg(any(
				not(all(target_family = "wasm", target_os = "unknown")),
				feature = "wasm-full"
			))]
			// a second handle on the client's terms, for the connections to tighten
			lock_transport: LockTransportSlot::observing(lease_terms.clone()),
			lease_terms,
		}
	}

	pub(crate) fn to_unauthed(&self) -> UnauthClient {
		self.unauthed.clone()
	}

	pub(crate) async fn set_bandwidth_limits(
		&self,
		upload_kbps: Option<NonZeroU32>,
		download_kbps: Option<NonZeroU32>,
	) {
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			let before = self.unauthed.state.upload_kbps.swap(
				upload_kbps.map_or(0, NonZeroU32::get),
				std::sync::atomic::Ordering::Relaxed,
			);
			futures::join!(
				set_upload_bandwidth_limit(&self.unauthed.state.upload_limiter, upload_kbps),
				self.unauthed
					.state
					.download_limiter
					.limiter
					.change_rate_per_sec(download_kbps)
			);
			// An upload's body goes out under the limit, so what the uploads took says nothing of
			// the link under another one. Forgotten once the new rate holds: an attempt started
			// before that is not paced.
			if before != upload_kbps.map_or(0, NonZeroU32::get) {
				self.unauthed.state.upload_pace.forget();
			}
		}
		// Whole chunks at a time, so no rate needs clamping. A chunk waits for the limit before it
		// is sent, so the time its response takes, the pace, is the link's under any limit.
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		futures::join!(
			self.unauthed
				.state
				.upload_limiter
				.change_paced_rate_per_sec(upload_kbps),
			self.unauthed
				.state
				.download_limiter
				.change_paced_rate_per_sec(download_kbps)
		);
	}
}

/// Logs a batched call's failure as its single call's failure is logged, naming the bulk route it
/// went through, and returns it.
fn log_batched_failure(route: &BulkRoute, endpoint: &'static str, e: Error) -> Error {
	logging::log_request_failure!(
		&e,
		endpoint,
		via = route.endpoint,
		error = %e,
		"request failed"
	);
	e
}

/// The progress callback a streamed response body reports to (bytes received, and the total when
/// the response states one), as the stacks and the listings above them take it: one instantiation
/// of each whatever closure a caller passes.
pub(crate) type ProgressCallback<'a> = dyn Fn(u64, Option<u64>) + Send + Sync + 'a;

/// A caller's progress closure as a [`ProgressCallback`], for a public entry point generic over
/// the closure to hand on to the listing code compiled once.
pub(crate) fn dyn_progress<F>(progress: Option<&F>) -> Option<&ProgressCallback<'_>>
where
	F: Fn(u64, Option<u64>) + Send + Sync,
{
	progress.map(|progress| progress as &ProgressCallback<'_>)
}

// Every typed entry point below is a thin wrapper: it serializes the request body and sends it
// through a stack generic over the wire format alone (the stack is compiled once per format, not
// once per request and response type), lending the stack a `deserialize::ResponseSlot` of its
// response type. The stack's `deserialize::DeserializeLayer` decodes each attempt's body into that
// slot inside the retry loop, so a body cut short or an `internal_error` answer is still sent
// again, and the entry point takes the response out of the slot once the stack has answered.

impl UnauthClient {
	pub(crate) fn state(&self) -> &SharedClientState {
		&self.state
	}

	pub(crate) async fn post<Req, Res>(
		&self,
		endpoint: Cow<'static, str>,
		body: &Req,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
		Req: Serialize + Debug,
	{
		let slot = ResponseSlot::new();
		let accepted = self
			.post_stack(
				endpoint,
				serialize::serialize_body(body),
				DeserializeLayer::<Json>::new(&slot),
			)
			.await?;
		slot.into_response(accepted)
	}

	/// The stack of [`Self::post`].
	async fn post_stack<W: WireFormat>(
		&self,
		endpoint: Cow<'static, str>,
		body: Result<Bytes, Error>,
		decode: DeserializeLayer<'_, W>,
	) -> Result<Accepted, Error> {
		let url = gateway_url(&endpoint);

		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(serialize::SerializeLayer) // required to fail on a body that did not serialize
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.state.limits.layer(RequestClass::Control)) // the class's concurrency limits
			.layer(self.state.retry.clone()) // required to map RetryError to Error
			.layer(self.state.rate_limiter.clone()) // optional
			.layer(decode) // required to decode the body into the response, and retry one cut short
			.layer(download_body::full::DownloadLayer::new()); // required to download full response body to bytes

		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder
					.layer(UploadBandwidthLimiterLayer::new(&self.state.upload_limiter)) // required to map Request to RequestBuilder
					.layer(self.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder.map_request(|r: Request<Bytes, reqwest::Url>| -> RequestBuilder {
					r.into_builder_map_body(|b| b)
				})
			}
		};

		builder
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(Request::new(
				RequestMethod::Post(body),
				url,
				self.reqwest_client.clone(),
			))
			.await
	}

	/// The body of a GET of the gateway's `endpoint`, without the API key: retried as any other
	/// request when `retry`, else sent once, so the result is how the request fares now.
	pub(crate) async fn get_body(
		&self,
		endpoint: Cow<'static, str>,
		retry: bool,
	) -> Result<Vec<u8>, Error> {
		let retry_layer = if retry {
			self.state.retry.clone()
		} else {
			self.state.retry.single_attempt()
		};
		let url = gateway_url(&endpoint);

		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.state.limits.layer(RequestClass::Control)) // the class's concurrency limits
			.layer(retry_layer) // required to map RetryError to Error
			.layer(self.state.rate_limiter.clone()) // optional
			.layer(download_body::full::DownloadLayer::new()) // required to download full response body to bytes
			.map_request(|request: Request<(), reqwest::Url>| {
				request.into_builder_map_body(|()| "")
			}); // required to map Request to RequestBuilder

		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder.layer(self.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder
			}
		};

		builder
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(Request::new(
				RequestMethod::Get,
				url,
				self.reqwest_client.clone(),
			))
			.await
	}

	pub(crate) async fn post_large_response<Req, Res>(
		&self,
		endpoint: Cow<'static, str>,
		body: &Req,
		callback: Option<&ProgressCallback<'_>>,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + Send,
		Req: Serialize + Debug + Sync,
	{
		let slot = ResponseSlot::new();
		let accepted = self
			.post_large_response_stack(
				endpoint,
				serialize::serialize_body(body),
				callback,
				DeserializeLayer::<Msgpack>::new(&slot),
			)
			.await?;
		slot.into_response(accepted)
	}

	/// The stack of [`Self::post_large_response`].
	async fn post_large_response_stack<W: WireFormat>(
		&self,
		endpoint: Cow<'static, str>,
		body: Result<Bytes, Error>,
		callback: Option<&ProgressCallback<'_>>,
		decode: DeserializeLayer<'_, W>,
	) -> Result<Accepted, Error> {
		let url = gateway_url(&endpoint);

		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(serialize::SerializeLayer) // required to fail on a body that did not serialize
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.state.limits.layer(RequestClass::Control)) // the class's concurrency limits
			.layer(self.state.retry.clone()) // required to map RetryError to Error
			.layer(self.state.rate_limiter.clone()) // optional
			.layer(decode) // required to decode the body into the response, and retry one cut short
			.layer(download_body::callback::DownloadWithCallbackLayer::new(
				callback,
			)); // required to download full response body to bytes

		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder
					.layer(UploadBandwidthLimiterLayer::new(&self.state.upload_limiter)) // required to map Request to RequestBuilder
					.layer(self.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder.map_request(|r: Request<Bytes, reqwest::Url>| -> RequestBuilder {
					r.into_builder_map_body(|b| b)
				})
			}
		};

		builder
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(Request::new(
				RequestMethod::Post(body),
				url,
				self.reqwest_client.clone(),
			))
			.await
	}

	/// Posts like [`Self::post_large_response`], but decodes the msgpack listing as it arrives
	/// and hands its `folders` and `files` to `sink` in batches instead of returning them. A sink
	/// is reset as each attempt starts, so after a retry it holds one copy.
	pub(crate) async fn post_streamed_large_response<Req, S>(
		&self,
		endpoint: Cow<'static, str>,
		body: &Req,
		sink: &S,
		callback: Option<&ProgressCallback<'_>>,
	) -> Result<(), Error>
	where
		Req: Serialize + Debug,
		S: msgpack_stream::ListingSink,
	{
		self.post_streamed_large_response_stack(
			endpoint,
			serialize::serialize_body(body),
			msgpack_stream::StreamDecodeLayer::new(sink, callback),
		)
		.await
	}

	/// The stack of [`Self::post_streamed_large_response`].
	async fn post_streamed_large_response_stack<S: msgpack_stream::ListingSink>(
		&self,
		endpoint: Cow<'static, str>,
		body: Result<Bytes, Error>,
		decode: msgpack_stream::StreamDecodeLayer<'_, S>,
	) -> Result<(), Error> {
		let url = gateway_url(&endpoint);

		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(serialize::SerializeLayer) // required to fail on a body that did not serialize
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.state.limits.layer(RequestClass::Control)) // the class's concurrency limits
			.layer(self.state.retry.clone()) // required to map RetryError to Error
			.layer(self.state.rate_limiter.clone()) // optional
			.layer(decode); // required to decode the body into the sink, and retry one cut short

		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder
					.layer(UploadBandwidthLimiterLayer::new(&self.state.upload_limiter)) // required to map Request to RequestBuilder
					.layer(self.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder.map_request(|r: Request<Bytes, reqwest::Url>| -> RequestBuilder {
					r.into_builder_map_body(|b| b)
				})
			}
		};

		builder
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(Request::new(
				RequestMethod::Post(body),
				url,
				self.reqwest_client.clone(),
			))
			.await
	}

	/// Streams a GET response body to bytes, invoking `callback(bytes_so_far, content_length)` as
	/// data arrives (throttled to one call per [`CALLBACK_INTERVAL`](crate::consts::CALLBACK_INTERVAL)).
	/// Lets callers report download progress *while a chunk arrives* rather than only once it is
	/// fully buffered — important for heavily-parallel downloads, where every in-flight chunk shares
	/// bandwidth and none completes (so none would report) for the first several seconds.
	///
	/// A chunk download of `net`: sent as a [`RequestClass::Transfer`], like its upload
	/// counterpart [`AuthClient::post_raw_bytes_auth`], and retried as one (see
	/// [`Self::transfer_stack`]). Any other GET sent through it would be waited for through an
	/// outage it has no claim to.
	pub(crate) async fn get_raw_bytes_with_callback<F>(
		&self,
		url: &str,
		endpoint: Cow<'static, str>,
		max_body_len: Option<usize>,
		callback: Option<&F>,
		net: crate::network::TransferNet,
	) -> Result<Vec<u8>, Error>
	where
		F: Fn(u64, Option<u64>) + MaybeSendSync,
	{
		let callback_layer = download_body::callback::DownloadWithCallbackLayer::new(callback);
		let callback_layer = match max_body_len {
			Some(max_body_len) => callback_layer.with_max_body_len(max_body_len),
			None => callback_layer,
		};
		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(transfer::CountRequestsLayer) // the transfer's requests in flight, waits included
			.layer(self.state.retry.clone()) // required to map RetryError to Error; waits hold no place
			.layer(bandwidth_limit::pace_downloads(&self.state)) // the web's limit, holding no place
			.layer(self.state.limits.layer(RequestClass::Transfer)) // the class's concurrency limits
			.layer(self.state.rate_limiter.clone()) // optional
			.map_request(|request: Request<(), reqwest::Url>| {
				request.into_builder_map_body(|()| bytes::Bytes::new())
			}) // required to map Request to RequestBuilder
			.layer(callback_layer); // stream the body to bytes (capped for chunk downloads)
		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder.layer(self.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder
			}
		};
		let timing = self.transfer_timing(0, net.clone(), None);
		builder
			.service_fn(move |request| {
				execute_request(request, Arc::clone(&self.state.answers), timing.clone())
			})
			.oneshot(
				Request::new(RequestMethod::Get, url, self.transfer_client.clone())
					.with_replay(Replay::Transfer(net)),
			)
			.await
	}

	/// How a chunk of a transfer whose request body is `body_len` bytes waits for its answer (see
	/// [`transfer::ResponseDeadline`]), with as many transfers sharing the link as may run.
	fn transfer_timing(
		&self,
		body_len: usize,
		net: crate::network::TransferNet,
		answer: Option<Arc<transfer::PendingAnswer>>,
	) -> transfer::Timing {
		#[cfg(test)]
		if self.state.untimed_transfers {
			return transfer::Timing::Standard;
		}
		// The upload limit, a body's to go out at when it is slower than the floor.
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		let upload_limit = match self
			.state
			.upload_kbps
			.load(std::sync::atomic::Ordering::Relaxed)
		{
			0 => None,
			kbps => Some(u64::from(kbps).saturating_mul(1000)),
		};
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		let upload_limit = None;
		transfer::Timing::Transfer {
			response: transfer::ResponseDeadline::transfer(
				u64::try_from(body_len).unwrap_or(u64::MAX),
				self.state.limits.transfer_concurrency(),
				transfer::body_rate(upload_limit),
				&self.state.upload_pace,
			),
			net,
			answer,
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			body_idle: self.state.read_timeout,
		}
	}
}

impl AuthClient {
	pub(crate) async fn get_auth<Res>(&self, endpoint: Cow<'static, str>) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
	{
		let slot = ResponseSlot::new();
		let accepted = self
			.get_auth_stack(endpoint, DeserializeLayer::<Json>::new(&slot))
			.await?;
		slot.into_response(accepted)
	}

	/// The stack of [`Self::get_auth`].
	async fn get_auth_stack<W: WireFormat>(
		&self,
		endpoint: Cow<'static, str>,
		decode: DeserializeLayer<'_, W>,
	) -> Result<Accepted, Error> {
		let url = gateway_url(&endpoint);

		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.unauthed.state.limits.layer(RequestClass::Control)) // the class's concurrency limits
			.layer(self.unauthed.state.retry.clone()) // required to map RetryError to Error
			.layer(self.unauthed.state.rate_limiter.clone()) // optional
			.layer(decode) // required to decode the body into the response, and retry one cut short
			.layer(download_body::full::DownloadLayer::new()) // required to download full response body to bytes
			.map_request(|request: Request<(), reqwest::Url>| {
				request.into_builder_map_body(|()| "")
			}); // required to map Request to RequestBuilder

		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder.layer(self.unauthed.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder
			}
		};

		builder
			.layer(auth::AuthLayer::new(&self.api_key))
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.unauthed.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(Request::new(
				RequestMethod::Get,
				url,
				self.unauthed.reqwest_client.clone(),
			))
			.await
	}

	pub(crate) async fn post_auth<Req, Res>(
		&self,
		endpoint: Cow<'static, str>,
		body: &Req,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
		Req: Serialize + Debug,
	{
		let slot = ResponseSlot::new();
		let accepted = self
			.post_auth_stack(
				endpoint,
				serialize::serialize_body(body),
				DeserializeLayer::<Json>::new(&slot),
			)
			.await?;
		slot.into_response(accepted)
	}

	/// The stack of [`Self::post_auth`].
	async fn post_auth_stack<W: WireFormat>(
		&self,
		endpoint: Cow<'static, str>,
		body: Result<Bytes, Error>,
		decode: DeserializeLayer<'_, W>,
	) -> Result<Accepted, Error> {
		let url = gateway_url(&endpoint);

		// This could be improved, all the boxes should be removable with type_alias_impl_trait
		// and using references instead of Arcs
		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(serialize::SerializeLayer) // required to fail on a body that did not serialize
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.unauthed.state.limits.layer(RequestClass::Control)) // the class's concurrency limits
			.layer(self.unauthed.state.retry.clone()) // required to map RetryError to Error
			.layer(self.unauthed.state.rate_limiter.clone()) // optional
			.layer(decode) // required to decode the body into the response, and retry one cut short
			.layer(download_body::full::DownloadLayer::new()); // required to download full response body to bytes

		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder
					.layer(UploadBandwidthLimiterLayer::new(
						&self.unauthed.state.upload_limiter,
					)) // required to map Request to RequestBuilder
					.layer(self.unauthed.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder.map_request(|r: Request<Bytes, reqwest::Url>| -> RequestBuilder {
					r.into_builder_map_body(|b| b)
				})
			}
		};

		builder
			.layer(AuthLayer::new(&self.api_key))
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.unauthed.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(Request::new(
				RequestMethod::Post(body),
				url,
				self.unauthed.reqwest_client.clone(),
			))
			.await // optional
	}

	/// [`Self::post_auth`] for a route with a bulk twin: with a batch window set, calls arriving
	/// together go out as one request to `route`, each getting the answer its single call would
	/// have got (see [`batch`]). With the window at zero, it is exactly `post_auth`.
	pub(crate) async fn post_batched<Req, Res>(
		&self,
		route: &'static BulkRoute,
		endpoint: &'static str,
		request: &Req,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
		Req: Serialize + Debug,
	{
		// only the decode depends on `Res`: the batching itself is compiled once for every route
		let reply = match self.batch_lane() {
			Some((lane, window)) => {
				self.call_batcher(route, endpoint, lane, window, route.split(request))
					.await
			}
			None => UndecodedReply::Alone,
		};
		match reply.decode::<Res>() {
			Reply::Alone => self.post_auth::<Req, Res>(endpoint.into(), request).await,
			Reply::Item(Ok(data)) => Ok(data),
			Reply::Item(Err(e)) => Err(log_batched_failure(
				route,
				endpoint,
				e.with_context(endpoint),
			)),
			// no context of its own: the stand-in reads as the shared error, which names the
			// bulk endpoint
			Reply::Failed(e) => Err(log_batched_failure(route, endpoint, e)),
		}
	}

	/// The calling task's lane and the batch window, or `None` when the call goes alone: the
	/// window is zero, or the task has no lane.
	fn batch_lane(&self) -> Option<(Lane, Duration)> {
		let window = self.unauthed.state.batch_window();
		if window.is_zero() {
			return None;
		}
		Some((batch::lane()?, window))
	}

	/// The batched part of [`Self::post_batched`]: `split` sent through the batcher, or
	/// [`UndecodedReply::Alone`] when the request did not split into a bulk item.
	async fn call_batcher(
		&self,
		route: &'static BulkRoute,
		endpoint: &'static str,
		lane: Lane,
		window: Duration,
		split: Option<Split>,
	) -> UndecodedReply {
		let Some(split) = split else {
			tracing::warn!(
				endpoint,
				via = route.endpoint,
				"request does not split into a bulk item; sending it alone"
			);
			return UndecodedReply::Alone;
		};
		self.batcher
			.call(route, lane, split, window, move |taken| async move {
				self.post_auth(route.endpoint.into(), &*taken).await
			})
			.await
	}

	pub(crate) async fn post_large_response_auth<Req, Res>(
		&self,
		endpoint: Cow<'static, str>,
		body: &Req,
		callback: Option<&ProgressCallback<'_>>,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
		Req: Serialize + Debug,
	{
		let slot = ResponseSlot::new();
		let accepted = self
			.post_large_response_auth_stack(
				endpoint,
				serialize::serialize_body(body),
				callback,
				DeserializeLayer::<Msgpack>::new(&slot),
			)
			.await?;
		slot.into_response(accepted)
	}

	/// The stack of [`Self::post_large_response_auth`].
	async fn post_large_response_auth_stack<W: WireFormat>(
		&self,
		endpoint: Cow<'static, str>,
		body: Result<Bytes, Error>,
		callback: Option<&ProgressCallback<'_>>,
		decode: DeserializeLayer<'_, W>,
	) -> Result<Accepted, Error> {
		let url = gateway_url(&endpoint);

		// This could be improved, all the boxes should be removable with type_alias_impl_trait
		// and using references instead of Arcs
		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(serialize::SerializeLayer) // required to fail on a body that did not serialize
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.unauthed.state.limits.layer(RequestClass::Control)) // the class's concurrency limits
			.layer(self.unauthed.state.retry.clone()) // required to map RetryError to Error
			.layer(self.unauthed.state.rate_limiter.clone()) // optional
			.layer(decode) // required to decode the body into the response, and retry one cut short
			.layer(download_body::callback::DownloadWithCallbackLayer::new(
				callback,
			)); // required to download full response body to bytes
		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder
					.layer(UploadBandwidthLimiterLayer::new(
						&self.unauthed.state.upload_limiter,
					)) // required to map Request to RequestBuilder
					.layer(self.unauthed.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder.map_request(|r: Request<Bytes, reqwest::Url>| -> RequestBuilder {
					r.into_builder_map_body(|b| b)
				})
			}
		};
		builder
			.layer(auth::AuthLayer::new(&self.api_key))
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.unauthed.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(Request::new(
				RequestMethod::Post(body),
				url,
				self.unauthed.reqwest_client.clone(),
			))
			.await
	}

	/// Posts like [`Self::post_large_response_auth`], but decodes the msgpack listing as it
	/// arrives and hands its `folders` and `files` to `sink` in batches instead of returning
	/// them. A sink is reset as each attempt starts, so after a retry it holds one copy.
	pub(crate) async fn post_streamed_large_response_auth<Req, S>(
		&self,
		endpoint: Cow<'static, str>,
		body: &Req,
		sink: &S,
		callback: Option<&ProgressCallback<'_>>,
	) -> Result<(), Error>
	where
		Req: Serialize + Debug,
		S: msgpack_stream::ListingSink,
	{
		self.post_streamed_large_response_auth_stack(
			endpoint,
			serialize::serialize_body(body),
			msgpack_stream::StreamDecodeLayer::new(sink, callback),
		)
		.await
	}

	/// The stack of [`Self::post_streamed_large_response_auth`].
	async fn post_streamed_large_response_auth_stack<S: msgpack_stream::ListingSink>(
		&self,
		endpoint: Cow<'static, str>,
		body: Result<Bytes, Error>,
		decode: msgpack_stream::StreamDecodeLayer<'_, S>,
	) -> Result<(), Error> {
		let url = gateway_url(&endpoint);

		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(serialize::SerializeLayer) // required to fail on a body that did not serialize
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.unauthed.state.limits.layer(RequestClass::Control)) // the class's concurrency limits
			.layer(self.unauthed.state.retry.clone()) // required to map RetryError to Error
			.layer(self.unauthed.state.rate_limiter.clone()) // optional
			.layer(decode); // required to decode the body into the sink, and retry one cut short
		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder
					.layer(UploadBandwidthLimiterLayer::new(
						&self.unauthed.state.upload_limiter,
					)) // required to map Request to RequestBuilder
					.layer(self.unauthed.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder.map_request(|r: Request<Bytes, reqwest::Url>| -> RequestBuilder {
					r.into_builder_map_body(|b| b)
				})
			}
		};
		builder
			.layer(auth::AuthLayer::new(&self.api_key))
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.unauthed.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(Request::new(
				RequestMethod::Post(body),
				url,
				self.unauthed.reqwest_client.clone(),
			))
			.await
	}

	/// Uploads one file chunk of `net`: sent as a [`RequestClass::Transfer`], so it waits for a
	/// transfer place before it takes a place in the request pool, and marked as a chunk for the
	/// retry layer ([`Replay::Transfer`]): a repeat stores the same chunk. Its only production
	/// caller is `api::v3::upload::upload_file_chunk`; any other raw body sent through it would take
	/// a transfer place, and be sent again, with no claim to either.
	///
	/// The retry layer sits above the transfer places, so a chunk that waits out a pause or an
	/// outage holds none, and every attempt waits for one anew.
	pub(crate) async fn post_raw_bytes_auth<Res>(
		&self,
		request: Bytes,
		url: &str,
		endpoint: Cow<'static, str>,
		net: crate::network::TransferNet,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
	{
		let slot = ResponseSlot::new();
		let answer = Arc::new(transfer::PendingAnswer::default());
		let timing =
			self.unauthed
				.transfer_timing(request.len(), net.clone(), Some(Arc::clone(&answer)));
		let accepted = self
			.post_chunk_stack(
				Request::new(
					RequestMethod::Post(request),
					url,
					self.unauthed.transfer_client.clone(),
				)
				.with_replay(Replay::Transfer(net)),
				endpoint,
				timing,
				DeserializeLayer::<Json>::new(&slot),
			)
			.await?;
		let response = slot.into_response(accepted)?;
		// its envelope says it succeeded: the link's pace hears of it
		answer.succeeded();
		Ok(response)
	}

	/// The stack of [`Self::post_raw_bytes_auth`].
	async fn post_chunk_stack<W: WireFormat>(
		&self,
		request: Request<Bytes, &str>,
		endpoint: Cow<'static, str>,
		timing: transfer::Timing,
		decode: DeserializeLayer<'_, W>,
	) -> Result<Accepted, Error> {
		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(transfer::CountRequestsLayer) // the transfer's requests in flight, waits included
			.layer(self.unauthed.state.retry.clone()) // required to map RetryError to Error; waits hold no place
			.layer(bandwidth_limit::pace_uploads(&self.unauthed.state)) // the web's limit, holding no place
			.layer(self.unauthed.state.limits.layer(RequestClass::Transfer)) // the class's concurrency limits
			.layer(self.unauthed.state.rate_limiter.clone()) // optional
			.layer(decode) // required to decode the body into the response, and retry one cut short
			.layer(download_body::full::DownloadLayer::new()); // required to download full response body to bytes

		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder
					.layer(UploadBandwidthLimiterLayer::new(
						&self.unauthed.state.upload_limiter,
					)) // required to map Request to RequestBuilder
					.layer(self.unauthed.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder.map_request(|r: Request<Bytes, reqwest::Url>| -> RequestBuilder {
					r.into_builder_map_body(|b| b)
				})
			}
		};

		builder
			.layer(auth::AuthLayer::new(&self.api_key))
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.unauthed.state.answers),
					timing.clone(),
				)
			})
			.oneshot(request)
			.await
	}

	/// [`Self::post_raw_bytes_auth`] for a lock request: sent as a [`RequestClass::Lock`], in the
	/// lock requests' own pool, so it waits neither for chunk transfers nor for the request pool.
	/// Of the lock's operations only an Acquire is sent a second time after a failure that leaves
	/// open whether it was processed: a repeat of it is granted again, and the lock's own loops
	/// send the others again, on their own schedule.
	pub(crate) async fn post_raw_bytes_auth_lock<Res>(
		&self,
		payload: &LockPayload,
		url: &str,
		endpoint: Cow<'static, str>,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
	{
		self.post_raw_bytes_auth_lock_reporting(payload, url, endpoint, ignore_failed_attempt)
			.await
	}

	/// [`Self::post_raw_bytes_auth_lock`], handing the error of each of its attempts that fails to
	/// `on_failed_attempt`, before the retry layer decides whether to send it again: the error the
	/// call returns is only the last attempt's.
	pub(crate) async fn post_raw_bytes_auth_lock_reporting<Res, F>(
		&self,
		payload: &LockPayload,
		url: &str,
		endpoint: Cow<'static, str>,
		on_failed_attempt: F,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
		F: Fn(&Error) + Clone + MaybeSendSync + 'static,
	{
		let replay = if payload.is_acquire() {
			Replay::Safe
		} else {
			Replay::Listed
		};
		self.post_raw_bytes_auth_with(
			payload.body(),
			url,
			endpoint,
			RequestClass::Lock,
			replay,
			on_failed_attempt,
		)
		.await
	}

	/// A raw body under the limits of `class`, `replay` saying whether the request can be sent a
	/// second time, handing the error of each failed attempt to `on_failed_attempt`.
	async fn post_raw_bytes_auth_with<Res, F>(
		&self,
		request: Bytes,
		url: &str,
		endpoint: Cow<'static, str>,
		class: RequestClass,
		replay: Replay,
		on_failed_attempt: F,
	) -> Result<Res, Error>
	where
		Res: DeserializeOwned + Debug + MaybeSend,
		F: Fn(&Error) + Clone + MaybeSendSync + 'static,
	{
		let slot = ResponseSlot::new();
		let accepted = self
			.post_raw_bytes_auth_stack(
				Request::new(
					RequestMethod::Post(request),
					url,
					self.unauthed.reqwest_client.clone(),
				)
				.with_replay(replay),
				endpoint,
				class,
				&on_failed_attempt,
				DeserializeLayer::<Json>::new(&slot),
			)
			.await?;
		slot.into_response(accepted)
	}

	/// The stack of [`Self::post_raw_bytes_auth_with`].
	async fn post_raw_bytes_auth_stack<W: WireFormat>(
		&self,
		request: Request<Bytes, &str>,
		endpoint: Cow<'static, str>,
		class: RequestClass,
		on_failed_attempt: &MaybeSendSyncRefFn<'_, Error>,
		decode: DeserializeLayer<'_, W>,
	) -> Result<Accepted, Error> {
		let builder = ServiceBuilder::new()
			.layer(logging::LogLayer::new(endpoint)) // optional logging
			.layer(url_parser::UrlParseLayer) // required to parse URL string to reqwest::Url
			.layer(self.unauthed.state.limits.layer(class)) // the class's concurrency limits
			.layer(self.unauthed.state.retry.clone()) // required to map RetryError to Error
			.layer(retry::OnFailedAttemptLayer::new(on_failed_attempt)) // sees every attempt's error
			.layer(self.unauthed.state.rate_limiter.clone()) // optional
			.layer(decode) // required to decode the body into the response, and retry one cut short
			.layer(download_body::full::DownloadLayer::new()); // required to download full response body to bytes

		let builder = {
			#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
			{
				builder
					.layer(UploadBandwidthLimiterLayer::new(
						&self.unauthed.state.upload_limiter,
					)) // required to map Request to RequestBuilder
					.layer(self.unauthed.state.download_limiter.clone()) // optional
			}
			#[cfg(all(target_family = "wasm", target_os = "unknown"))]
			{
				builder.map_request(|r: Request<Bytes, reqwest::Url>| -> RequestBuilder {
					r.into_builder_map_body(|b| b)
				})
			}
		};

		builder
			.layer(auth::AuthLayer::new(&self.api_key))
			.service_fn(move |request| {
				execute_request(
					request,
					Arc::clone(&self.unauthed.state.answers),
					transfer::Timing::Standard,
				)
			})
			.oneshot(request)
			.await
	}
}

#[derive(Clone, Debug)]
enum RequestMethod<Body> {
	Get,
	Post(Body),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ResponseType {
	#[default]
	Standard,
	Large,
}

#[derive(Clone, Debug)]
struct Request<Body, Url> {
	method: RequestMethod<Body>,
	/// Set by the stack's [`deserialize::DeserializeLayer`] (or
	/// [`msgpack_stream::StreamDecodeLayer`]) to the format it decodes; a stack without one asks
	/// for the default.
	response_type: ResponseType,
	url: Url,
	client: reqwest::Client,
	replay: Replay,
}

/// What says whether a request can be sent a second time (see [`retry::Replayable`]).
#[derive(Clone, Debug)]
enum Replay {
	/// Its method and URL, by the list in [`replay`].
	Listed,
	/// Its caller, for a request whose URL does not tell: a lock Acquire, which shares its path
	/// with the lock's other operations.
	Safe,
	/// Its caller, for a chunk of the transfer, up or down: it can be sent a second time, and is
	/// worth waiting for while the network is away.
	Transfer(crate::network::TransferNet),
}

impl<Body, Url> Request<Body, Url> {
	fn new(method: RequestMethod<Body>, url: Url, client: reqwest::Client) -> Self {
		Self {
			method,
			response_type: ResponseType::Standard,
			url,
			client,
			replay: Replay::Listed,
		}
	}

	fn with_replay(self, replay: Replay) -> Self {
		Self { replay, ..self }
	}
}

impl<Body> retry::Replayable for Request<Body, reqwest::Url> {
	fn is_replay_safe(&self) -> bool {
		match (&self.replay, &self.method) {
			(Replay::Safe | Replay::Transfer(_), _) => true,
			(Replay::Listed, RequestMethod::Get) => {
				replay::is_replay_safe(&reqwest::Method::GET, &self.url)
			}
			(Replay::Listed, RequestMethod::Post(_)) => {
				replay::is_replay_safe(&reqwest::Method::POST, &self.url)
			}
		}
	}

	fn transfer(&self) -> Option<&crate::network::TransferNet> {
		match &self.replay {
			Replay::Transfer(net) => Some(net),
			Replay::Listed | Replay::Safe => None,
		}
	}

	fn rotate_host(&mut self) -> Option<&'static str> {
		let next = self.url.host_str().and_then(crate::network::rotated_host)?;
		// a host name of the list always parses
		self.url.set_host(Some(next)).ok()?;
		Some(next)
	}
}

impl<Body> Request<Body, reqwest::Url> {
	fn into_builder_map_body<B>(self, map_body: impl FnOnce(Body) -> B) -> RequestBuilder
	where
		B: Into<reqwest::Body>,
	{
		let request = match self.method {
			RequestMethod::Get => self.client.get(self.url),
			RequestMethod::Post(body) => post_request(self.client, self.url, map_body(body)),
		};
		if self.response_type == ResponseType::Large {
			request.header(
				HeaderName::from_static("msgpack"),
				HeaderValue::from_static("1"),
			)
		} else {
			request
		}
	}
}

fn post_request(
	client: reqwest::Client,
	url: impl IntoUrl,
	body: impl Into<reqwest::Body>,
) -> reqwest::RequestBuilder {
	client.post(url).body(body).header(
		reqwest::header::CONTENT_TYPE,
		HeaderValue::from_static("application/json"),
	)
}

impl From<Request<Bytes, reqwest::Url>> for RequestBuilder {
	fn from(req: Request<Bytes, reqwest::Url>) -> Self {
		req.into_builder_map_body(|body| body)
	}
}

// Native-only: the timeouts are applied via reqwest's native builder, and these tests drive a real
// local TCP server.
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod client_timeout_tests;

#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod pre_send_connect_tests;

// Native-only: the JSON cases drive a real local TCP server.
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod response_retry_tests;

// Native-only: they drive the real entry points through a scripted local proxy.
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod request_class_tests;

// Pins the clamp through `max_concurrency`, which the constructor feeds from the same
// `transfer_concurrency` as the limits; the semaphores' counts are pinned in `class_limit`'s tests.
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod concurrency_limit_tests;

#[cfg(test)]
mod thumbnail_gate_tests;

#[cfg(test)]
mod min_memory_budget_tests;

// Native-only: they run on tokio's paused clock.
#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod transfer_order_tests;

#[cfg(all(test, feature = "http-provider"))]
mod memory_budget_validation_tests;

#[cfg(all(test, feature = "uniffi"))]
mod js_client_config_tests;
