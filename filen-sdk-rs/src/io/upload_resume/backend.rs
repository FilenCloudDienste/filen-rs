//! What a resuming upload asks of the server, behind a trait so its policy runs against a fake.

use std::{borrow::Cow, sync::Arc};

use chrono::{DateTime, Utc};
use filen_types::fs::Uuid;

use crate::{
	Error, ErrorKind,
	auth::{Client, http::SharedClientState},
	connect::ParentTargets,
	crypto::{file::FileKey, shared::MetaCrypter},
	fs::{
		categories::NonRootItemType,
		file::{
			BaseFile, RemoteFile,
			write::{
				RemoteFileInfo, UploadCompletion, encrypt_and_upload_chunk_data,
				register_upload_under_lock, remote_file_from_upload,
			},
		},
	},
	sync::lock::ResourceLock,
};

/// The server side of a resuming upload.
pub(crate) trait ResumeBackend: Sync {
	/// The client state whose memory budget the chunks are read into.
	fn state(&self) -> &SharedClientState;

	/// The account's metadata crypter, which journals are sealed with.
	fn crypter(&self) -> Arc<impl MetaCrypter + 'static>;

	/// A new file key, for an upload started over.
	fn make_file_key(&self) -> FileKey;

	fn now(&self) -> DateTime<Utc>;

	/// Encrypts `data` and uploads it as chunk `idx` of `file`, handing back the buffer, cleared,
	/// and where the server stored it.
	fn upload_chunk(
		&self,
		file: &BaseFile,
		upload_key: &str,
		idx: u64,
		data: Vec<u8>,
	) -> impl Future<Output = Result<(Vec<u8>, RemoteFileInfo), Error>> + Send;

	/// The file `uuid`, if the server has it.
	fn find_file(
		&self,
		uuid: Uuid,
	) -> impl Future<Output = Result<Option<RemoteFile>, Error>> + Send;

	/// Registers the upload of `file`, whose chunks are all on the server, and adds it to the links
	/// and shares of its parent, under the drive lock.
	fn register(
		&self,
		file: &BaseFile,
		upload_key: &str,
		completion: UploadCompletion,
		info: RemoteFileInfo,
	) -> impl Future<Output = Result<RemoteFile, Error>> + Send;

	/// Adds `file`, registered by an earlier upload whose answer was lost, to the links and shares
	/// of its parent it is not in yet, under the drive lock.
	fn propagate_existing(
		&self,
		file: &RemoteFile,
	) -> impl Future<Output = Result<(), Error>> + Send;
}

/// How a resuming upload takes the drive lock it registers under.
pub(crate) trait RegisterLock: Sync {
	/// Takes the drive lock: before the upload is registered, and again after each wait for the
	/// network while registering, during which the lock is let go.
	fn lock_drive(&self) -> impl Future<Output = Result<Arc<ResourceLock>, Error>> + Send;

	/// Runs under `lock` each time it is taken to register the upload of the file `own`; an
	/// error ends the upload with nothing more sent.
	fn check_target(
		&self,
		own: Uuid,
		lock: &Arc<ResourceLock>,
	) -> impl Future<Output = Result<(), Error>> + Send {
		let _ = (own, lock);
		std::future::ready(Ok(()))
	}
}

/// The client's own lock cache and acquisition schedule.
pub(crate) struct ClientLock<'a>(pub(crate) &'a Client);

impl RegisterLock for ClientLock<'_> {
	fn lock_drive(&self) -> impl Future<Output = Result<Arc<ResourceLock>, Error>> + Send {
		self.0.lock_drive()
	}
}

/// [`ResumeBackend`] over a logged-in client, taking the drive lock as `lock` does.
pub(crate) struct ClientResumeBackend<'a, L> {
	pub(crate) client: &'a Client,
	pub(crate) lock: L,
}

impl<L: RegisterLock> ResumeBackend for ClientResumeBackend<'_, L> {
	fn state(&self) -> &SharedClientState {
		self.client.client().state()
	}

	fn crypter(&self) -> Arc<impl MetaCrypter + 'static> {
		self.client.crypter()
	}

	fn make_file_key(&self) -> FileKey {
		self.client.make_file_key()
	}

	fn now(&self) -> DateTime<Utc> {
		Utc::now()
	}

	async fn upload_chunk(
		&self,
		file: &BaseFile,
		upload_key: &str,
		idx: u64,
		data: Vec<u8>,
	) -> Result<(Vec<u8>, RemoteFileInfo), Error> {
		encrypt_and_upload_chunk_data(self.client, file, upload_key, idx, data).await
	}

	async fn find_file(&self, uuid: Uuid) -> Result<Option<RemoteFile>, Error> {
		match self.client.get_file(uuid).await {
			Ok(file) => Ok(Some(file)),
			Err(e) if e.kind() == ErrorKind::FileNotFound => Ok(None),
			Err(e) => Err(e),
		}
	}

	async fn register(
		&self,
		file: &BaseFile,
		upload_key: &str,
		completion: UploadCompletion,
		info: RemoteFileInfo,
	) -> Result<RemoteFile, Error> {
		// Every lock taken to register under is checked, the first and each taken again.
		let locked = || async {
			let lock = self.lock.lock_drive().await?;
			self.lock.check_target(file.uuid(), &lock).await?;
			Ok(lock)
		};
		let (response, lock) = register_upload_under_lock(
			self.client,
			locked().await?,
			file,
			upload_key,
			completion,
			locked,
		)
		.await?;
		// The caller keeps `file` to start the upload over if registering fails.
		let remote = remote_file_from_upload(file.clone(), response, info, completion);
		// `lock` is held until the file is added to its parent's links and shares.
		self.client
			.update_item_with_maybe_connected_parent(
				&lock,
				NonRootItemType::File(Cow::Borrowed(&remote)),
				ParentTargets::All,
			)
			.await?;
		Ok(remote)
	}

	async fn propagate_existing(&self, file: &RemoteFile) -> Result<(), Error> {
		let lock = self.lock.lock_drive().await?;
		self.client
			.update_item_with_maybe_connected_parent(
				&lock,
				NonRootItemType::File(Cow::Borrowed(file)),
				ParentTargets::Missing,
			)
			.await
	}
}
