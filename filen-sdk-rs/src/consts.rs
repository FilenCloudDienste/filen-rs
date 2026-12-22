use std::{
	num::{NonZeroU32, NonZeroUsize},
	time::Duration,
};

use filen_types::auth::{AuthVersion, FileEncryptionVersion, MetaEncryptionVersion};

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
const GATEWAY_URLS: [&str; 8] = [
	"https://gateway.filen.io",
	"https://gateway.filen.net",
	"https://gateway.filen-1.net",
	"https://gateway.filen-2.net",
	"https://gateway.filen-3.net",
	"https://gateway.filen-4.net",
	"https://gateway.filen-5.net",
	"https://gateway.filen-6.net",
];

/// How many hosts serve each kind of transfer.
pub(crate) const TRANSFER_HOSTS: usize = 8;

const EGEST_URLS: [&str; TRANSFER_HOSTS] = [
	"https://egest.filen.io",
	"https://egest.filen.net",
	"https://egest.filen-1.net",
	"https://egest.filen-2.net",
	"https://egest.filen-3.net",
	"https://egest.filen-4.net",
	"https://egest.filen-5.net",
	"https://egest.filen-6.net",
];

const INGEST_URLS: [&str; TRANSFER_HOSTS] = [
	"https://ingest.filen.io",
	"https://ingest.filen.net",
	"https://ingest.filen-1.net",
	"https://ingest.filen-2.net",
	"https://ingest.filen-3.net",
	"https://ingest.filen-4.net",
	"https://ingest.filen-5.net",
	"https://ingest.filen-6.net",
];

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub fn random_gateway_url() -> &'static str {
	GATEWAY_URLS[rand::random_range(0..GATEWAY_URLS.len())]
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub fn random_gateway_url() -> &'static str {
	"https://gateway.filen.io"
}

pub fn gateway_url(path: &str) -> String {
	format!("{}/{}", random_gateway_url(), path)
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub fn random_egest_url() -> &'static str {
	EGEST_URLS[rand::random_range(0..EGEST_URLS.len())]
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub fn random_egest_url() -> &'static str {
	"https://egest.filen.io"
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub fn random_ingest_url() -> &'static str {
	INGEST_URLS[rand::random_range(0..INGEST_URLS.len())]
}

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub fn random_ingest_url() -> &'static str {
	"https://ingest.filen.io"
}

/// The hosts that serve the same kind of transfer as `host` (a host name, no scheme), when it is
/// one of them: the egest hosts for an egest host, the ingest hosts for an ingest one. A transfer's
/// request that failed is sent to another of them.
pub(crate) fn transfer_hosts(host: &str) -> Option<[&'static str; TRANSFER_HOSTS]> {
	let host_of = |url: &'static str| url.strip_prefix("https://").unwrap_or(url);
	[INGEST_URLS, EGEST_URLS]
		.into_iter()
		.map(|urls| urls.map(host_of))
		.find(|hosts| hosts.contains(&host))
}

pub const V2FILE_ENCRYPTION_VERSION: FileEncryptionVersion = FileEncryptionVersion::V2;
pub const V2META_ENCRYPTION_VERSION: MetaEncryptionVersion = MetaEncryptionVersion::V2;
pub const NEW_ACCOUNT_AUTH_VERSION: AuthVersion = AuthVersion::V2;

pub const CHUNK_SIZE: usize = 1024 * 1024; // 1MiB
pub const CHUNK_SIZE_U64: u64 = CHUNK_SIZE as u64;
pub const FILE_CHUNK_SIZE: NonZeroU32 = NonZeroU32::new(1024 * 1024).unwrap(); // 1 MiB
pub const FILE_CHUNK_SIZE_EXTRA: NonZeroU32 = NonZeroU32::new(28).unwrap(); // auth tag (16) + nonce (12)
pub const FILE_CHUNK_SIZE_EXTRA_USIZE: usize = FILE_CHUNK_SIZE_EXTRA.get() as usize;
/// Bytes one chunk takes in memory, with its encryption overhead.
pub(crate) const FULL_CHUNK_BYTES: usize = CHUNK_SIZE + FILE_CHUNK_SIZE_EXTRA_USIZE;

/// Bound on concurrent small operations: in-flight entries of a recursive upload, cache
/// fetches, and a copy's concurrent operations. Memory is bounded separately by the client's
/// memory semaphore; this stops thousands of tiny items from fanning out at once.
pub(crate) const MAX_SMALL_PARALLEL_REQUESTS: usize = 64;
pub(crate) const MAX_OPEN_FILES: usize = 64;

pub const RSA_KEY_SIZE: usize = 4096;

/// How often callbacks should be called during long operations
pub(crate) const CALLBACK_INTERVAL: Duration = Duration::from_millis(200);

/// Most items one batch of a streamed recursive listing holds before it is handed on. Smaller on
/// wasm, whose 1 GiB heap holds the batch beside everything already listed.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) const LISTING_BATCH_MAX_ITEMS: NonZeroUsize = NonZeroUsize::new(10_000).unwrap();
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) const LISTING_BATCH_MAX_ITEMS: NonZeroUsize = NonZeroUsize::new(2_000).unwrap();

/// Most encoded bytes of items one batch of a streamed recursive listing holds before it is
/// handed on, so a batch of unusually large items stays small too.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) const LISTING_BATCH_MAX_BYTES: NonZeroUsize =
	NonZeroUsize::new(8 * 1024 * 1024).unwrap();
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) const LISTING_BATCH_MAX_BYTES: NonZeroUsize =
	NonZeroUsize::new(2 * 1024 * 1024).unwrap();
