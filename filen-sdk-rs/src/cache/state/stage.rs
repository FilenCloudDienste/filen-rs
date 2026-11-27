//! The resync's [`ListingSink`]: it takes one sync root's listing a batch at a time, decrypts and
//! converts each batch off the worker, and hands it to the worker to stage (`sql/diff`), awaiting
//! the write before the listing reads on. The worker writes between listing batches, inside the
//! island that lists under the drive lock, because the sink cannot reach the worker's connection
//! itself: a `rusqlite::Connection` is not `Sync`.

use std::sync::{Mutex, MutexGuard, PoisonError};

use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::{
	auth::http::msgpack_stream::{ListingBatch, ListingSink, SinkStop},
	cache::{
		CacheError,
		sql::{UndecodableItem, diff::StagedItem},
	},
	fs::categories::collect::ListingDecrypter,
	io::{RemoteDirectory, RemoteFile},
	runtime::do_cpu_intensive,
	util::MaybeSendBoxFuture,
};

use super::{convert_dir, convert_file};

/// One write to the stage, which the worker makes between listing batches.
pub(super) struct StageWrite {
	pub(super) anchor: Uuid,
	/// Drop what is staged for `anchor` first.
	pub(super) replace: bool,
	pub(super) items: Vec<StagedItem>,
	pub(super) ack: oneshot::Sender<Result<(), CacheError>>,
}

/// Why listing a sync root into the stage failed.
pub(super) enum ListingFailed {
	/// The listing request failed; its root is classified by this error.
	Request(crate::Error),
	/// Staging a batch failed. The DB, not the listing, failed, so the resync stops.
	Stage(Box<CacheError>),
}

impl From<crate::Error> for ListingFailed {
	fn from(error: crate::Error) -> Self {
		Self::Request(error)
	}
}

/// What a root's listing left beside its staged rows.
pub(super) struct StagedListing {
	/// Whether it staged any item.
	pub(super) listed_any: bool,
	/// The records it could not make cacheable, in listing order.
	pub(super) errors: Vec<CacheError>,
	/// Those of them whose metadata did not decode, which the cache keeps on record.
	pub(super) undecodable: Vec<UndecodableItem>,
}

/// A sink that stages one sync root's listing, `anchor`'s, through the worker.
pub(super) struct StageSink<'a, D> {
	anchor: Uuid,
	decrypter: D,
	writes: &'a mpsc::Sender<StageWrite>,
	state: Mutex<SinkState>,
}

struct SinkState {
	/// The next write drops what an earlier attempt staged for the root.
	replace: bool,
	listed_any: bool,
	errors: Vec<CacheError>,
	undecodable: Vec<UndecodableItem>,
	/// Why the sink stopped the listing, if a write failed.
	failure: Option<CacheError>,
}

impl Default for SinkState {
	fn default() -> Self {
		Self {
			replace: true,
			listed_any: false,
			errors: Vec::new(),
			undecodable: Vec::new(),
			failure: None,
		}
	}
}

/// A batch converted to staged items, with the records that could not be.
pub(super) struct PreparedBatch {
	pub(super) items: Vec<StagedItem>,
	pub(super) errors: Vec<CacheError>,
	pub(super) undecodable: Vec<UndecodableItem>,
	/// A record that converted but did not encode.
	failure: Option<CacheError>,
}

impl PreparedBatch {
	fn new(capacity: usize) -> Self {
		Self {
			items: Vec::with_capacity(capacity),
			errors: Vec::new(),
			undecodable: Vec::new(),
			failure: None,
		}
	}

	fn push(&mut self, uuid: Uuid, staged: Result<StagedItem, rkyv::rancor::Error>) {
		match staged {
			Ok(item) => self.items.push(item),
			Err(e) => {
				self.failure.get_or_insert_with(|| {
					CacheError::db(
						rusqlite::Error::ToSqlConversionFailure(Box::new(e)),
						format!("resync: encoding the listed record of {uuid}"),
					)
				});
			}
		}
	}
}

pub(super) fn prepare_dirs(dirs: Vec<RemoteDirectory>) -> PreparedBatch {
	let mut batch = PreparedBatch::new(dirs.len());
	for dir in dirs {
		if let Some(dir) = convert_dir(dir, &mut batch.errors, &mut batch.undecodable) {
			batch.push(dir.uuid, StagedItem::dir(&dir));
		}
	}
	batch
}

pub(super) fn prepare_files(files: Vec<RemoteFile>) -> PreparedBatch {
	let mut batch = PreparedBatch::new(files.len());
	for file in files {
		if let Some(file) = convert_file(file, &mut batch.errors, &mut batch.undecodable) {
			batch.push(file.uuid, StagedItem::file(&file));
		}
	}
	batch
}

impl<'a, D> StageSink<'a, D>
where
	D: ListingDecrypter<DecryptedDir = RemoteDirectory, DecryptedFile = RemoteFile>,
{
	pub(super) fn new(anchor: Uuid, decrypter: D, writes: &'a mpsc::Sender<StageWrite>) -> Self {
		Self {
			anchor,
			decrypter,
			writes,
			state: Mutex::default(),
		}
	}

	fn lock(&self) -> MutexGuard<'_, SinkState> {
		self.state.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Hand `items` to the worker and wait for it to stage them. `None` if the worker no longer
	/// serves the stage, which it does for as long as it polls the listing.
	async fn write(&self, replace: bool, items: Vec<StagedItem>) -> Option<Result<(), CacheError>> {
		let (ack, staged) = oneshot::channel();
		self.writes
			.send(StageWrite {
				anchor: self.anchor,
				replace,
				items,
				ack,
			})
			.await
			.ok()?;
		staged.await.ok()
	}

	/// The root's listing once its request returned `listed`. A failed request leaves nothing
	/// staged for the root, nor does a retried one that listed nothing on its last attempt.
	pub(super) async fn finish(
		self,
		listed: Result<(), crate::Error>,
	) -> Result<StagedListing, ListingFailed> {
		let state = std::mem::take(&mut *self.lock());
		if let Some(failure) = state.failure {
			return Err(ListingFailed::Stage(Box::new(failure)));
		}
		if listed.is_err() || state.replace {
			match self.write(true, Vec::new()).await {
				Some(Ok(())) | None => {}
				Some(Err(e)) => return Err(ListingFailed::Stage(Box::new(e))),
			}
		}
		listed?;
		Ok(StagedListing {
			listed_any: state.listed_any,
			errors: state.errors,
			undecodable: state.undecodable,
		})
	}

	/// Record a prepared batch's conversion failures, and take whether its write replaces the root's
	/// earlier rows. `Err` if a record did not encode.
	fn note(&self, batch: &mut PreparedBatch) -> Result<bool, SinkStop> {
		let mut state = self.lock();
		state.errors.append(&mut batch.errors);
		state.undecodable.append(&mut batch.undecodable);
		if let Some(failure) = batch.failure.take() {
			state.failure = Some(failure);
			return Err(SinkStop);
		}
		state.listed_any |= !batch.items.is_empty();
		Ok(state.replace)
	}
}

impl<D> ListingSink for StageSink<'_, D>
where
	D: ListingDecrypter<DecryptedDir = RemoteDirectory, DecryptedFile = RemoteFile>,
{
	type Dir = D::Dir;
	type File = D::File;

	fn reset(&self) {
		*self.lock() = SinkState::default();
	}

	fn on_batch(
		&self,
		batch: ListingBatch<Self::Dir, Self::File>,
	) -> MaybeSendBoxFuture<'_, Result<(), SinkStop>> {
		Box::pin(async move {
			let decrypter = &self.decrypter;
			let mut prepared = match batch {
				ListingBatch::Dirs(dirs) => {
					do_cpu_intensive(|| prepare_dirs(decrypter.decrypt_dirs(dirs))).await
				}
				ListingBatch::Files(files) => {
					do_cpu_intensive(|| prepare_files(decrypter.decrypt_files(files))).await
				}
			};
			let replace = self.note(&mut prepared)?;
			if prepared.items.is_empty() {
				return Ok(());
			}
			match self.write(replace, prepared.items).await {
				Some(Ok(())) => {
					self.lock().replace = false;
					Ok(())
				}
				Some(Err(e)) => {
					self.lock().failure = Some(e);
					Err(SinkStop)
				}
				// The worker stopped serving the stage: the listing fails like any other stop.
				None => Err(SinkStop),
			}
		})
	}
}
