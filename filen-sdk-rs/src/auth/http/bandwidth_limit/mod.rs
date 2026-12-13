#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::num::NonZeroU32;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod download;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod pace;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
mod upload;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const BYTES_PER_KILOBYTE: NonZeroU32 = NonZeroU32::new(1024).unwrap();
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const BYTES_PER_KILOBYTE_USIZE: usize = BYTES_PER_KILOBYTE.get() as usize;

#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use download::{DownloadBandwidthLimiterLayer, new_download_bandwidth_limiter};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) use upload::{
	UploadBandwidthLimiterLayer, new_upload_bandwidth_limiter, set_upload_bandwidth_limit,
};

/// The upload pacing of a chunk stack, above the transfer gate: on the web only, where a body
/// goes out whole (see [`pace`]); natively the body itself is paced, below.
pub(crate) fn pace_uploads(state: &super::SharedClientState) -> PaceUploads<'_> {
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	{
		pace::PaceUploadLayer(&state.upload_limiter)
	}
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	{
		let _ = state;
		tower::layer::util::Identity::new()
	}
}

/// [`pace_uploads`] for downloads.
pub(crate) fn pace_downloads(state: &super::SharedClientState) -> PaceDownloads<'_> {
	#[cfg(all(target_family = "wasm", target_os = "unknown"))]
	{
		pace::PaceDownloadLayer(&state.download_limiter)
	}
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	{
		let _ = state;
		tower::layer::util::Identity::new()
	}
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) type PaceUploads<'a> = pace::PaceUploadLayer<'a>;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) type PaceUploads<'a> = tower::layer::util::Identity;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) type PaceDownloads<'a> = pace::PaceDownloadLayer<'a>;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) type PaceDownloads<'a> = tower::layer::util::Identity;
