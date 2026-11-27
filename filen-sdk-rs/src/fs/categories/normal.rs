use std::{
	borrow::Cow,
	sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use filen_types::{
	api::v3::dir::download,
	fs::{ParentUuid, Uuid},
};
#[cfg(feature = "multi-threaded-crypto")]
use rayon::iter::ParallelIterator;

use crate::{
	Error, ErrorKind, api,
	auth::{
		Client,
		http::{
			ProgressCallback, dyn_progress,
			msgpack_stream::{ListingBatch, ListingSink, SinkStop},
		},
	},
	crypto::shared::MetaCrypter,
	fs::{
		HasParent, HasUUID,
		categories::{Category, DirType, NonRootItemType, fs::CategoryFS},
		dir::RootDirectory,
		file::meta::FileMeta,
	},
	io::{RemoteDirectory, RemoteFile},
	runtime::{blocking_join, do_cpu_intensive},
	util::{IntoMaybeParallelIterator, MaybeSendBoxFuture},
};

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Normal;

impl Category for Normal {
	type Client = Client;
	type Root = RootDirectory;
	type Dir = RemoteDirectory;
	type RootFile = RemoteFile;
	type File = RemoteFile;
}

impl CategoryFS for Normal {
	type ListDirContext<'a> = ();
	async fn list_dir<F>(
		client: &Self::Client,
		parent: &DirType<'_, Self>,
		progress: Option<&F>,
		_context: Self::ListDirContext<'_>,
	) -> Result<(Vec<Self::Dir>, Vec<Self::File>), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		list_parent_uuid(
			client,
			ParentUuid::Uuid(parent.uuid()),
			dyn_progress(progress),
		)
		.await
	}

	async fn list_dir_recursive<F>(
		client: &Self::Client,
		parent: &DirType<'_, Self>,
		progress: Option<&F>,
		_context: Self::ListDirContext<'_>,
	) -> Result<(Vec<Self::Dir>, Vec<Self::File>), Error>
	where
		F: Fn(u64, Option<u64>) + Send + Sync,
	{
		list_recursive_parent_uuid(client, parent.uuid(), dyn_progress(progress)).await
	}

	async fn dir_size(
		client: &Self::Client,
		dir: &DirType<'_, Self>,
		_context: Self::ListDirContext<'_>,
	) -> Result<super::fs::DirSizeInfo, Error> {
		let request = match dir {
			DirType::Root(r) => api::v3::dir::size::Request {
				uuid: r.uuid(),
				sharer_id: None,
				receiver_id: None,
				trash: false,
			},
			DirType::Dir(d) => api::v3::dir::size::Request {
				uuid: d.uuid(),
				sharer_id: None,
				receiver_id: None,
				trash: d.parent().is_trash(),
			},
		};
		api::v3::dir::size::post(client.client(), &request)
			.await
			.map(|resp| super::fs::DirSizeInfo {
				size: resp.size,
				files: resp.files,
				dirs: resp.dirs,
			})
	}
}

#[tracing::instrument(name = "list_dir_recursive", skip_all, fields(parent_uuid = %parent_uuid))]
pub(crate) async fn list_recursive_parent_uuid(
	client: &Client,
	parent_uuid: Uuid,
	progress: Option<&ProgressCallback<'_>>,
) -> Result<(Vec<RemoteDirectory>, Vec<RemoteFile>), Error> {
	let sink = CollectingSink {
		crypter: client.crypter(),
		listing: Mutex::default(),
	};
	let listed = list_recursive_into(client, parent_uuid, &sink, progress).await;
	sink.into_listing(listed)
}

/// Lists `parent_uuid` recursively into `sink`, its items still encrypted, a batch at a time.
/// The listing includes `parent_uuid` itself, as the one dir without a parent.
pub(crate) async fn list_recursive_into<S>(
	client: &Client,
	parent_uuid: Uuid,
	sink: &S,
	progress: Option<&ProgressCallback<'_>>,
) -> Result<(), Error>
where
	S: ListingSink<Dir = download::Directory<'static>, File = download::File<'static>>,
{
	api::v3::dir::download::post_streamed(
		client.client(),
		&api::v3::dir::download::Request {
			uuid: ParentUuid::Uuid(parent_uuid),
			skip_cache: false,
		},
		sink,
		progress,
	)
	.await
}

/// A sink that decrypts each batch and collects the whole listing, in the server's order.
struct CollectingSink<C> {
	crypter: Arc<C>,
	listing: Mutex<CollectedListing>,
}

#[derive(Default)]
struct CollectedListing {
	dirs: Vec<RemoteDirectory>,
	files: Vec<RemoteFile>,
	/// Why the sink stopped the listing, if it did.
	error: Option<Error>,
}

impl<C> CollectingSink<C> {
	fn lock(&self) -> MutexGuard<'_, CollectedListing> {
		self.listing.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The listing once the request returned `listed`: the sink's own error, if it stopped the
	/// listing, comes before the request's.
	fn into_listing(
		self,
		listed: Result<(), Error>,
	) -> Result<(Vec<RemoteDirectory>, Vec<RemoteFile>), Error> {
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

	/// Appends a converted batch to its list, or stops the listing when its memory cannot be had.
	fn append<T>(
		&self,
		items: Vec<T>,
		list: fn(&mut CollectedListing) -> &mut Vec<T>,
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

impl<C> ListingSink for CollectingSink<C>
where
	C: MetaCrypter,
{
	type Dir = download::Directory<'static>;
	type File = download::File<'static>;

	fn reset(&self) {
		*self.lock() = CollectedListing::default();
	}

	fn on_batch(
		&self,
		batch: ListingBatch<Self::Dir, Self::File>,
	) -> MaybeSendBoxFuture<'_, Result<(), SinkStop>> {
		Box::pin(async move {
			let crypter = &*self.crypter;
			match batch {
				ListingBatch::Dirs(dirs) => {
					let dirs = do_cpu_intensive(|| decrypt_dirs(dirs, crypter)).await;
					self.append(dirs, |listing| &mut listing.dirs)
				}
				ListingBatch::Files(files) => {
					let files = do_cpu_intensive(|| decrypt_files(files, crypter)).await;
					self.append(files, |listing| &mut listing.files)
				}
			}
		})
	}
}

/// Decrypts a batch of listed dirs, dropping the listed dir itself, the one without a parent.
fn decrypt_dirs(
	dirs: Vec<download::Directory<'static>>,
	crypter: &impl MetaCrypter,
) -> Vec<RemoteDirectory> {
	dirs.into_maybe_par_iter()
		.filter_map(|response_dir| {
			Some(RemoteDirectory::blocking_from_encrypted(
				response_dir.uuid,
				// the request returns the base dir for the request as one of its dirs, we filter
				// it out here
				response_dir.parent?,
				response_dir.color,
				response_dir.favorited,
				response_dir.timestamp,
				response_dir.meta,
				crypter,
			))
		})
		.collect()
}

fn decrypt_files(
	files: Vec<download::File<'static>>,
	crypter: &impl MetaCrypter,
) -> Vec<RemoteFile> {
	files
		.into_maybe_par_iter()
		.map(|f| {
			let meta = FileMeta::blocking_from_encrypted(f.metadata, crypter, f.version);
			RemoteFile::from_meta(
				f.uuid,
				f.stable_uuid,
				f.parent,
				f.chunks_size,
				f.chunks,
				f.region,
				f.bucket,
				f.timestamp,
				f.favorited,
				meta,
			)
		})
		.collect()
}

/// When listing the trash, the backend returns each item's *original* parent as a plain uuid.
/// Rewrap it as `Trash(original)` so a trashed item uniformly carries both facts, matching what
/// `get_file`/`get_dir` produce for a single trashed item.
fn wrap_trash_parent(parent: ParentUuid, is_trash: bool) -> ParentUuid {
	match (is_trash, parent) {
		(true, ParentUuid::Uuid(original)) => ParentUuid::Trash(original),
		_ => parent,
	}
}

#[tracing::instrument(name = "list_dir_contents", skip_all, fields(parent = %parent_uuid))]
pub(crate) async fn list_parent_uuid(
	client: &Client,
	parent_uuid: ParentUuid,
	progress: Option<&ProgressCallback<'_>>,
) -> Result<(Vec<RemoteDirectory>, Vec<RemoteFile>), Error> {
	let is_trash = parent_uuid.is_trash();
	let (files, dirs) = api::v3::dir::content::post_large(
		client.client(),
		&api::v3::dir::content::Request { uuid: parent_uuid },
		progress,
	)
	.await
	.map(|resp| (resp.files, resp.dirs))?;

	let crypter = client.crypter();

	do_cpu_intensive(|| {
		let (dirs, files) = blocking_join!(
			|| dirs
				.into_maybe_par_iter()
				.map(|d| {
					RemoteDirectory::blocking_from_encrypted(
						d.uuid,
						wrap_trash_parent(d.parent, is_trash),
						d.color,
						d.favorited.unwrap_or(false),
						d.timestamp,
						d.meta,
						&*crypter,
					)
				})
				.collect::<Vec<_>>(),
			|| files
				.into_maybe_par_iter()
				.map(|f| {
					let meta = FileMeta::blocking_from_encrypted(f.metadata, &*crypter, f.version);
					Ok::<RemoteFile, Error>(RemoteFile::from_meta(
						f.uuid,
						f.stable_uuid,
						wrap_trash_parent(f.parent, is_trash),
						f.size,
						f.chunks,
						f.region,
						f.bucket,
						f.timestamp,
						f.favorited,
						meta,
					))
				})
				.collect::<Result<Vec<_>, _>>()
		);

		Ok((dirs, files?))
	})
	.await
}

impl From<RemoteDirectory> for DirType<'static, Normal> {
	fn from(value: RemoteDirectory) -> Self {
		Self::Dir(Cow::Owned(value))
	}
}

impl From<RootDirectory> for DirType<'static, Normal> {
	fn from(value: RootDirectory) -> Self {
		Self::Root(Cow::Owned(value))
	}
}

impl<'a> From<&'a RemoteDirectory> for DirType<'a, Normal> {
	fn from(value: &'a RemoteDirectory) -> Self {
		Self::Dir(Cow::Borrowed(value))
	}
}

impl<'a> From<&'a RootDirectory> for DirType<'a, Normal> {
	fn from(value: &'a RootDirectory) -> Self {
		Self::Root(Cow::Borrowed(value))
	}
}

impl From<RemoteDirectory> for NonRootItemType<'static, Normal> {
	fn from(value: RemoteDirectory) -> Self {
		Self::Dir(Cow::Owned(value))
	}
}

impl From<RemoteFile> for NonRootItemType<'static, Normal> {
	fn from(value: RemoteFile) -> Self {
		Self::File(Cow::Owned(value))
	}
}

impl<'a> From<&'a RemoteDirectory> for NonRootItemType<'a, Normal> {
	fn from(value: &'a RemoteDirectory) -> Self {
		Self::Dir(Cow::Borrowed(value))
	}
}

impl<'a> From<&'a RemoteFile> for NonRootItemType<'a, Normal> {
	fn from(value: &'a RemoteFile) -> Self {
		Self::File(Cow::Borrowed(value))
	}
}
