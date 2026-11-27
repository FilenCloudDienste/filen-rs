//! A [`ListingSink`] that decrypts each batch of a streamed recursive listing and collects the
//! whole listing, for the categories whose `list_dir_recursive` returns it in one piece.

use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::de::DeserializeOwned;

use crate::{
	Error, ErrorKind,
	auth::http::msgpack_stream::{ListingBatch, ListingSink, SinkStop},
	runtime::do_cpu_intensive,
	util::MaybeSendBoxFuture,
};

/// How one surface's listed items are decrypted: its wire elements and what they become.
pub(crate) trait ListingDecrypter: Send + Sync {
	/// An element of the response's `folders` array.
	type Dir: DeserializeOwned + Send;
	/// An element of the response's `files` array.
	type File: DeserializeOwned + Send;
	type DecryptedDir: Send;
	type DecryptedFile: Send;

	/// Decrypts a batch of dirs. A dir it drops, such as the listed dir itself, is left out.
	fn decrypt_dirs(&self, dirs: Vec<Self::Dir>) -> Vec<Self::DecryptedDir>;
	fn decrypt_files(&self, files: Vec<Self::File>) -> Vec<Self::DecryptedFile>;
}

/// A sink that decrypts each batch and collects the whole listing, in the server's order.
pub(crate) struct CollectingSink<D: ListingDecrypter> {
	decrypter: D,
	listing: Mutex<CollectedListing<D>>,
}

/// A whole decrypted listing: its dirs and its files.
pub(crate) type DecryptedListing<D> = (
	Vec<<D as ListingDecrypter>::DecryptedDir>,
	Vec<<D as ListingDecrypter>::DecryptedFile>,
);

struct CollectedListing<D: ListingDecrypter> {
	dirs: Vec<D::DecryptedDir>,
	files: Vec<D::DecryptedFile>,
	/// Why the sink stopped the listing, if it did.
	error: Option<Error>,
}

impl<D: ListingDecrypter> Default for CollectedListing<D> {
	fn default() -> Self {
		Self {
			dirs: Vec::new(),
			files: Vec::new(),
			error: None,
		}
	}
}

impl<D: ListingDecrypter> CollectingSink<D> {
	pub(crate) fn new(decrypter: D) -> Self {
		Self {
			decrypter,
			listing: Mutex::default(),
		}
	}

	fn lock(&self) -> MutexGuard<'_, CollectedListing<D>> {
		self.listing.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The listing once the request returned `listed`: the sink's own error, if it stopped the
	/// listing, comes before the request's.
	pub(crate) fn into_listing(
		self,
		listed: Result<(), Error>,
	) -> Result<DecryptedListing<D>, Error> {
		let CollectedListing { dirs, files, error } = self
			.listing
			.into_inner()
			.unwrap_or_else(PoisonError::into_inner);
		if let Some(error) = error {
			return Err(error);
		}
		listed?;
		Ok((dirs, files))
	}

	/// Appends a decrypted batch to its list, or stops the listing when its memory cannot be had.
	fn append<T>(
		&self,
		items: Vec<T>,
		list: fn(&mut CollectedListing<D>) -> &mut Vec<T>,
	) -> Result<(), SinkStop> {
		let mut listing = self.lock();
		if let Err(e) = list(&mut listing).try_reserve(items.len()) {
			listing.error = Some(Error::custom_with_source(
				ErrorKind::InsufficientMemory,
				e,
				Some("failed to allocate memory for the listing"),
			));
			return Err(SinkStop);
		}
		list(&mut listing).extend(items);
		Ok(())
	}
}

impl<D: ListingDecrypter> ListingSink for CollectingSink<D> {
	type Dir = D::Dir;
	type File = D::File;

	fn reset(&self) {
		*self.lock() = CollectedListing::default();
	}

	fn on_batch(
		&self,
		batch: ListingBatch<Self::Dir, Self::File>,
	) -> MaybeSendBoxFuture<'_, Result<(), SinkStop>> {
		Box::pin(async move {
			let decrypter = &self.decrypter;
			match batch {
				ListingBatch::Dirs(dirs) => {
					let dirs = do_cpu_intensive(|| decrypter.decrypt_dirs(dirs)).await;
					self.append(dirs, |listing| &mut listing.dirs)
				}
				ListingBatch::Files(files) => {
					let files = do_cpu_intensive(|| decrypter.decrypt_files(files)).await;
					self.append(files, |listing| &mut listing.files)
				}
			}
		})
	}
}

#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
mod tests {
	use super::*;

	/// Keeps the even dirs and every file, so a dropped dir is visible.
	struct EvenDirs;

	impl ListingDecrypter for EvenDirs {
		type Dir = u32;
		type File = u32;
		type DecryptedDir = u32;
		type DecryptedFile = u32;

		fn decrypt_dirs(&self, dirs: Vec<u32>) -> Vec<u32> {
			dirs.into_iter().filter(|d| d % 2 == 0).collect()
		}

		fn decrypt_files(&self, files: Vec<u32>) -> Vec<u32> {
			files
		}
	}

	#[tokio::test]
	async fn batches_collect_in_order_without_the_dirs_the_decrypter_drops() {
		let sink = CollectingSink::new(EvenDirs);
		sink.on_batch(ListingBatch::Dirs(vec![0, 1, 2]))
			.await
			.unwrap();
		sink.on_batch(ListingBatch::Files(vec![10, 11]))
			.await
			.unwrap();
		sink.on_batch(ListingBatch::Dirs(vec![3, 4])).await.unwrap();
		sink.on_batch(ListingBatch::Files(vec![12])).await.unwrap();
		let (dirs, files) = sink.into_listing(Ok(())).unwrap();
		assert_eq!(dirs, [0, 2, 4]);
		assert_eq!(files, [10, 11, 12]);
	}

	#[tokio::test]
	async fn a_reset_drops_what_an_earlier_attempt_collected() {
		let sink = CollectingSink::new(EvenDirs);
		sink.on_batch(ListingBatch::Dirs(vec![0, 2])).await.unwrap();
		sink.on_batch(ListingBatch::Files(vec![10])).await.unwrap();
		sink.reset();
		sink.on_batch(ListingBatch::Dirs(vec![4])).await.unwrap();
		let (dirs, files) = sink.into_listing(Ok(())).unwrap();
		assert_eq!(dirs, [4]);
		assert_eq!(files, Vec::<u32>::new());
	}

	#[tokio::test]
	async fn a_failed_request_fails_the_listing() {
		let sink = CollectingSink::new(EvenDirs);
		sink.on_batch(ListingBatch::Dirs(vec![0])).await.unwrap();
		let e = sink
			.into_listing(Err(Error::custom(ErrorKind::Response, "cut")))
			.unwrap_err();
		assert_eq!(e.kind(), ErrorKind::Response);
	}
}
