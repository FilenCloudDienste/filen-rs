use std::borrow::Cow;

use chrono::{DateTime, SubsecRound, Utc};
use filen_types::{
	auth::FileEncryptionVersion,
	crypto::{Blake3Hash, MaybeEncrypted},
	fs::{ObjectType, ParentUuid, StableUuid, Uuid},
	traits::CowHelpers,
};
use meta::DecryptedFileMeta;
use traits::{File, HasFileInfo, HasFileMeta, HasRemoteFileInfo, UpdateFileMeta};

use crate::{
	auth::Client,
	crypto::{file::FileKey, shared::MetaCrypter},
	error::Error,
	fs::{
		SetRemoteInfo,
		file::meta::{FileMeta, FileMetaChanges},
		name::{EntryNameError, ValidatedName},
	},
	runtime::blocking_join,
};

use super::{HasMeta, HasName, HasParent, HasRemoteInfo, HasType, HasUUID};

#[cfg(feature = "cache")]
pub mod cache;
pub(crate) mod chunk;
pub mod client_impl;
pub mod enums;
pub(crate) mod exif;
#[cfg(any(feature = "wasm-full", feature = "uniffi"))]
pub mod js_impl;
#[cfg(any(feature = "wasm-full", feature = "uniffi", feature = "napi"))]
pub mod js_lookup;
pub mod meta;
pub mod read;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub(crate) mod service_worker;
pub mod traits;
pub mod write;

pub struct FileBuilder {
	uuid: Uuid,
	key: FileKey,

	name: ValidatedName,
	parent: Uuid,

	mime: Option<String>,
	created: Option<DateTime<Utc>>,
	modified: Option<DateTime<Utc>>,

	parse_exif: bool,
	override_with_exif: bool,

	build_creation_time: DateTime<Utc>,
}

impl FileBuilder {
	pub(crate) fn new(
		name: &str,
		parent_uuid: Uuid,
		client: &Client,
	) -> Result<Self, EntryNameError> {
		Ok(Self::new_valid_name(
			ValidatedName::try_from(name)?,
			Uuid::new_v4(),
			parent_uuid,
			client,
		))
	}

	pub(crate) fn new_valid_name(
		name: ValidatedName,
		uuid: Uuid,
		parent_uuid: Uuid,
		client: &Client,
	) -> Self {
		Self {
			uuid,
			name,
			parent: parent_uuid,
			key: client.make_file_key(),
			mime: None,
			created: None,
			modified: None,
			parse_exif: true,
			override_with_exif: true,
			build_creation_time: Utc::now().round_subsecs(3),
		}
	}

	pub fn mime(mut self, mime: String) -> Self {
		self.mime = Some(mime);
		self
	}

	pub fn created(mut self, created: DateTime<Utc>) -> Self {
		self.created = Some(created);
		self
	}

	pub fn modified(mut self, modified: DateTime<Utc>) -> Self {
		self.modified = Some(modified);
		self
	}

	pub fn key(mut self, key: FileKey) -> Self {
		self.key = key;
		self
	}

	/// Should not be used outside of testing
	pub fn uuid(mut self, uuid: Uuid) -> Self {
		self.uuid = uuid;
		self
	}

	/// Disable EXIF/track metadata parsing entirely for this upload.
	pub fn no_exif(mut self) -> Self {
		self.parse_exif = false;
		self
	}

	/// Disable overriding caller-supplied `created`/`modified` with EXIF-derived times.
	/// EXIF parsing still runs (gated by [`Self::no_exif`]) but only fills unset values.
	pub fn no_exif_override(mut self) -> Self {
		self.override_with_exif = false;
		self
	}

	pub fn get_uuid(&self) -> Uuid {
		self.uuid
	}

	pub fn get_created(&self) -> Option<DateTime<Utc>> {
		self.created
	}

	pub fn get_modified(&self) -> Option<DateTime<Utc>> {
		self.modified
	}

	pub fn get_name(&self) -> &str {
		self.name.as_ref()
	}

	pub(crate) fn get_parse_exif(&self) -> bool {
		self.parse_exif
	}

	pub(crate) fn get_override_with_exif(&self) -> bool {
		self.override_with_exif
	}

	pub(crate) fn get_builder_creation_time(&self) -> DateTime<Utc> {
		self.build_creation_time
	}

	pub fn build(self) -> BaseFile {
		BaseFile {
			root: RootFile {
				uuid: self.uuid,
				mime: make_mime(self.name.as_ref(), self.mime),
				name: self.name,
				key: self.key,
				created: self.created.unwrap_or_else(Utc::now).round_subsecs(3),
				modified: self.modified.unwrap_or_else(Utc::now).round_subsecs(3),
			},
			parent: self.parent,
		}
	}
}

pub struct FileBuilderOptionalName {
	name: Option<ValidatedName>,
	uuid: Uuid,
	parent: Uuid,

	mime: Option<String>,
	created: Option<DateTime<Utc>>,
	modified: Option<DateTime<Utc>>,

	parse_exif: bool,
	override_with_exif: bool,
}

impl FileBuilderOptionalName {
	pub fn new(parent_uuid: Uuid) -> Self {
		Self {
			name: None,
			uuid: Uuid::new_v4(),
			parent: parent_uuid,
			mime: None,
			created: None,
			modified: None,
			parse_exif: true,
			override_with_exif: true,
		}
	}

	/// Disable EXIF/track metadata parsing entirely for this upload.
	pub fn no_exif(&mut self) -> &mut Self {
		self.parse_exif = false;
		self
	}

	/// Disable overriding caller-supplied `created`/`modified` with EXIF-derived times.
	pub fn no_exif_override(&mut self) -> &mut Self {
		self.override_with_exif = false;
		self
	}

	pub fn name(&mut self, name: &str) -> Result<&mut Self, EntryNameError> {
		self.name = Some(ValidatedName::try_from(name)?);
		Ok(self)
	}

	/// Upload as a new version of the remote file that holds `name`, under that exact name and
	/// without validating it (see [`ValidatedName::held_by_remote`]).
	#[cfg(feature = "sync-engine")]
	pub(crate) fn name_held_by_remote(&mut self, name: &str) -> &mut Self {
		self.name = Some(ValidatedName::held_by_remote(name));
		self
	}

	pub fn mime(&mut self, mime: String) -> &mut Self {
		self.mime = Some(mime);
		self
	}

	pub fn created(&mut self, created: DateTime<Utc>) -> &mut Self {
		self.created = Some(created);
		self
	}

	pub fn modified(&mut self, modified: DateTime<Utc>) -> &mut Self {
		self.modified = Some(modified);
		self
	}

	pub fn into_builder<'a>(
		self,
		name_maker: &'a impl Fn() -> Result<&'a str, Error>,
		client: &Client,
	) -> Result<FileBuilder, Error> {
		let name = match self.name {
			Some(name) => name,
			None => ValidatedName::try_from(name_maker()?)?,
		};
		let mut builder = FileBuilder::new_valid_name(name, self.uuid, self.parent, client);

		if let Some(mime) = self.mime {
			builder = builder.mime(mime);
		}
		if let Some(created) = self.created {
			builder = builder.created(created);
		}
		if let Some(modified) = self.modified {
			builder = builder.modified(modified);
		}
		builder.parse_exif = self.parse_exif;
		builder.override_with_exif = self.override_with_exif;

		Ok(builder)
	}

	pub fn get_name(&self) -> Option<&str> {
		self.name.as_ref().map(|n| n.as_ref())
	}

	pub fn get_uuid(&self) -> Uuid {
		self.uuid
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootFile {
	pub uuid: Uuid,
	pub name: ValidatedName,
	pub mime: String,
	pub key: FileKey,
	pub created: DateTime<Utc>,
	pub modified: DateTime<Utc>,
}

impl RootFile {
	pub fn uuid(&self) -> Uuid {
		self.uuid
	}

	pub fn name(&self) -> &str {
		self.name.as_ref()
	}

	pub fn mime(&self) -> &str {
		&self.mime
	}

	pub fn key(&self) -> &FileKey {
		&self.key
	}

	pub fn created(&self) -> DateTime<Utc> {
		self.created
	}

	pub fn last_modified(&self) -> DateTime<Utc> {
		self.modified
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseFile {
	pub root: RootFile,
	pub parent: Uuid,
}

impl BaseFile {
	pub fn uuid(&self) -> Uuid {
		self.root.uuid()
	}

	pub fn name(&self) -> &str {
		self.root.name()
	}

	pub fn mime(&self) -> &str {
		self.root.mime()
	}

	pub fn key(&self) -> &FileKey {
		self.root.key()
	}

	pub fn created(&self) -> DateTime<Utc> {
		self.root.created()
	}

	pub fn last_modified(&self) -> DateTime<Utc> {
		self.root.last_modified()
	}

	pub fn set_modified_now(&mut self) {
		self.root.modified = Utc::now().round_subsecs(3);
	}

	pub fn parent(&self) -> Uuid {
		self.parent
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile<Id = StableUuid> {
	pub uuid: Uuid,
	/// The file's identity, as reported by the surface it was listed from.
	///
	/// For the normal drive (`Id = StableUuid`) this is the server-minted
	/// whole-life id: unlike `uuid`, it survives content edits and version
	/// restores. For a file just returned by an upload, `stable_uuid == uuid`
	/// means the upload created a new file, while `stable_uuid != uuid` means
	/// it edited an existing one (and this is that file's lifetime id).
	///
	/// Public-link and shared-in listings never carry the field on the wire, so
	/// files from those surfaces are [`AnonymousRemoteFile`] and this slot is
	/// `()` — there is no identity to report, and nothing stands in for one.
	pub stable_uuid: Id,
	pub meta: FileMeta<'static>,

	pub parent: ParentUuid,
	pub size: u64,
	pub favorited: bool,
	pub region: String,
	pub bucket: String,
	pub timestamp: DateTime<Utc>,
	pub chunks: u64,
}

/// A file listed from a surface whose wire payload has no `stableUUID` field:
/// public-link directory listings and shared-in listings. The `()` in the
/// stable-id slot is the type stating that the surface reports no whole-life
/// identity for this file — it is not a placeholder for one, and no `uuid` may
/// be substituted.
pub type AnonymousRemoteFile = RemoteFile<()>;

impl<Id: Send + Sync> PartialEq<BaseFile> for RemoteFile<Id> {
	fn eq(&self, other: &BaseFile) -> bool {
		self.uuid == other.uuid()
			&& self.parent == other.parent
			&& self.name() == Some(other.name())
			&& self.mime() == Some(other.mime())
			&& self.key() == Some(other.key())
			&& self.created() == Some(other.created())
			&& self.last_modified() == Some(other.last_modified())
	}
}

impl<Id> RemoteFile<Id> {
	#[allow(clippy::too_many_arguments)]
	pub fn from_meta(
		uuid: impl Into<Uuid>,
		stable_uuid: Id,
		parent: ParentUuid,
		fallback_size: u64,
		chunks: u64,
		region: impl Into<String>,
		bucket: impl Into<String>,
		timestamp: DateTime<Utc>,
		favorited: bool,
		meta: FileMeta<'static>,
	) -> Self {
		let uuid = uuid.into();
		let size = match &meta {
			FileMeta::Decoded(decrypted) => decrypted.size,
			_ => fallback_size,
		};
		Self {
			uuid,
			stable_uuid,
			meta,
			parent,
			size,
			favorited,
			region: region.into(),
			bucket: bucket.into(),
			timestamp,
			chunks,
		}
	}

	/// Drops the stable-id slot, yielding the same file as it would have been
	/// listed from a surface that reports no identity. Used where a listing of
	/// identity-carrying files feeds a category that has none.
	pub fn into_anonymous(self) -> AnonymousRemoteFile {
		RemoteFile {
			uuid: self.uuid,
			stable_uuid: (),
			meta: self.meta,
			parent: self.parent,
			size: self.size,
			favorited: self.favorited,
			region: self.region,
			bucket: self.bucket,
			timestamp: self.timestamp,
			chunks: self.chunks,
		}
	}
}

impl RemoteFile<StableUuid> {
	/// The server-minted whole-life id for this file. See the field docs on
	/// [`RemoteFile::stable_uuid`] for its semantics.
	pub fn stable_uuid(&self) -> StableUuid {
		self.stable_uuid
	}
}

pub struct FlatRemoteFile {
	pub uuid: Uuid,
	pub stable_uuid: StableUuid,
	pub parent: ParentUuid,
	pub name: String,
	pub mime: String,
	pub key: FileKey,
	pub created: DateTime<Utc>,
	pub modified: DateTime<Utc>,
	pub size: u64,
	pub chunks: u64,
	pub favorited: bool,
	pub region: String,
	pub bucket: String,
	pub timestamp: DateTime<Utc>,
	pub hash: Option<Blake3Hash>,
}

impl From<FlatRemoteFile> for RemoteFile {
	fn from(file: FlatRemoteFile) -> Self {
		Self {
			uuid: file.uuid,
			stable_uuid: file.stable_uuid,
			parent: file.parent,
			size: file.size,
			favorited: file.favorited,
			region: file.region,
			bucket: file.bucket,
			timestamp: file.timestamp,
			chunks: file.chunks,
			meta: FileMeta::Decoded(DecryptedFileMeta {
				size: file.size,
				name: Cow::Owned(file.name),
				mime: Cow::Owned(file.mime),
				key: file.key,
				created: Some(file.created.round_subsecs(3)),
				last_modified: file.modified.round_subsecs(3),
				hash: file.hash,
			}),
		}
	}
}

impl<Id: Send + Sync> HasUUID for RemoteFile<Id> {
	fn uuid(&self) -> Uuid {
		self.uuid
	}
}

impl<Id: Send + Sync> HasParent for RemoteFile<Id> {
	fn parent(&self) -> &ParentUuid {
		&self.parent
	}
}

impl<Id: Send + Sync> HasName for RemoteFile<Id> {
	fn name(&self) -> Option<&str> {
		self.meta.name()
	}
}

impl<Id> HasFileMeta for RemoteFile<Id> {
	fn get_meta(&self) -> &FileMeta<'_> {
		&self.meta
	}
}

impl<Id> UpdateFileMeta for RemoteFile<Id> {
	fn update_meta(&mut self, changes: FileMetaChanges) -> Result<(), Error> {
		self.meta.apply_changes(changes)
	}
}

impl<Id: Send + Sync> HasMeta for RemoteFile<Id> {
	fn get_meta_string(&self) -> Option<Cow<'_, str>> {
		self.meta.try_to_string()
	}
}

impl<Id: Send + Sync> HasType for RemoteFile<Id> {
	fn object_type(&self) -> ObjectType {
		ObjectType::File
	}
}

impl<Id> HasFileInfo for RemoteFile<Id> {
	fn mime(&self) -> Option<&str> {
		self.meta.mime()
	}

	fn created(&self) -> Option<DateTime<Utc>> {
		self.meta.created()
	}

	fn last_modified(&self) -> Option<DateTime<Utc>> {
		self.meta.last_modified()
	}

	fn size(&self) -> u64 {
		self.size
	}

	fn chunks(&self) -> u64 {
		self.chunks
	}

	fn key(&self) -> Option<&FileKey> {
		self.meta.key()
	}
}

impl<Id: Send + Sync> HasRemoteInfo for RemoteFile<Id> {
	fn favorited(&self) -> bool {
		self.favorited
	}

	fn timestamp(&self) -> DateTime<Utc> {
		self.timestamp
	}
}

impl<Id: Send + Sync> SetRemoteInfo for RemoteFile<Id> {
	fn set_favorited(&mut self, value: bool) {
		self.favorited = value;
	}
}

impl<Id: Send + Sync> HasRemoteFileInfo for RemoteFile<Id> {
	fn region(&self) -> &str {
		&self.region
	}

	fn bucket(&self) -> &str {
		&self.bucket
	}

	fn hash(&self) -> Option<Blake3Hash> {
		self.meta.hash()
	}
}

impl<Id> PartialEq<RemoteRootFile> for RemoteFile<Id> {
	fn eq(&self, other: &RemoteRootFile) -> bool {
		self.meta == other.meta
			&& self.uuid == other.uuid
			&& self.size == other.size
			&& self.region == other.region
			&& self.bucket == other.bucket
			&& self.chunks == other.chunks
	}
}

impl<Id: Send + Sync> File for RemoteFile<Id> {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRootFile {
	pub(crate) uuid: Uuid,
	pub(crate) size: u64,
	pub(crate) region: String,
	pub(crate) bucket: String,
	pub(crate) chunks: u64,
	pub(crate) timestamp: DateTime<Utc>,
	pub(crate) meta: FileMeta<'static>,
}

impl RemoteRootFile {
	pub fn from_meta(
		uuid: Uuid,
		size: u64,
		chunks: u64,
		region: impl Into<String>,
		bucket: impl Into<String>,
		timestamp: DateTime<Utc>,
		meta: FileMeta<'static>,
	) -> Self {
		Self {
			uuid,
			meta,
			size,
			region: region.into(),
			bucket: bucket.into(),
			timestamp,
			chunks,
		}
	}
}

impl HasUUID for RemoteRootFile {
	fn uuid(&self) -> Uuid {
		self.uuid
	}
}

impl HasName for RemoteRootFile {
	fn name(&self) -> Option<&str> {
		self.meta.name()
	}
}

impl HasFileMeta for RemoteRootFile {
	fn get_meta(&self) -> &FileMeta<'_> {
		&self.meta
	}
}

impl UpdateFileMeta for RemoteRootFile {
	fn update_meta(&mut self, changes: FileMetaChanges) -> Result<(), Error> {
		self.meta.apply_changes(changes)
	}
}

impl HasMeta for RemoteRootFile {
	fn get_meta_string(&self) -> Option<Cow<'_, str>> {
		// If this fails, I want it to panic
		// as this is a logic error
		self.meta.try_to_string()
	}
}

impl HasType for RemoteRootFile {
	fn object_type(&self) -> ObjectType {
		ObjectType::File
	}
}

impl HasFileInfo for RemoteRootFile {
	fn mime(&self) -> Option<&str> {
		self.meta.mime()
	}

	fn created(&self) -> Option<DateTime<Utc>> {
		self.meta.created()
	}

	fn last_modified(&self) -> Option<DateTime<Utc>> {
		self.meta.last_modified()
	}

	fn size(&self) -> u64 {
		self.size
	}

	fn chunks(&self) -> u64 {
		self.chunks
	}

	fn key(&self) -> Option<&FileKey> {
		self.meta.key()
	}
}

impl HasRemoteInfo for RemoteRootFile {
	fn favorited(&self) -> bool {
		false
	}

	fn timestamp(&self) -> DateTime<Utc> {
		self.timestamp
	}
}

impl HasRemoteFileInfo for RemoteRootFile {
	fn region(&self) -> &str {
		&self.region
	}

	fn bucket(&self) -> &str {
		&self.bucket
	}

	fn hash(&self) -> Option<Blake3Hash> {
		self.meta.hash()
	}
}

impl<Id> PartialEq<RemoteFile<Id>> for RemoteRootFile {
	fn eq(&self, other: &RemoteFile<Id>) -> bool {
		self.meta == other.meta
			&& self.uuid == other.uuid
			&& self.size == other.size
			&& self.region == other.region
			&& self.bucket == other.bucket
			&& self.chunks == other.chunks
	}
}

impl File for RemoteRootFile {}

pub(crate) fn make_mime(name: &str, mime: Option<String>) -> String {
	mime.unwrap_or(
		mime_guess::from_path(name)
			.first_or_octet_stream()
			.to_string(),
	)
}

/// A [`RemoteFile`] plus the extra state flags v3/file reports about it.
///
/// `versioned` is the only way to tell that a resolvable uuid has been superseded by a
/// same-name re-upload: the archived object keeps resolving byte-identical (parent
/// unchanged, not trashed), so nothing on [`RemoteFile`] itself can express it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileWithInfo {
	pub file: RemoteFile,
	pub versioned: bool,
	/// The file is in the trash.
	pub trash: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileVersion {
	pub(crate) bucket: String,
	pub(crate) region: String,
	pub(crate) chunks: u64,
	pub(crate) size: u64,
	pub(crate) metadata: FileMeta<'static>,
	pub(crate) timestamp: DateTime<Utc>,
	pub(crate) uuid: Uuid,
	pub(crate) stable_uuid: StableUuid,
}

impl FileVersion {
	pub fn size(&self) -> u64 {
		self.size
	}

	pub fn timestamp(&self) -> DateTime<Utc> {
		self.timestamp
	}

	pub fn metadata(&self) -> &FileMeta<'_> {
		&self.metadata
	}

	/// The uuid of this specific version. Matches the file's current `uuid`
	/// for the live head; never use it as the file's identity — that is
	/// [`FileVersion::stable_uuid`].
	pub fn uuid(&self) -> Uuid {
		self.uuid
	}

	/// The whole-life id of the file this version belongs to — identical for
	/// every version of the same file.
	pub fn stable_uuid(&self) -> StableUuid {
		self.stable_uuid
	}

	pub(crate) fn blocking_from_response(
		crypter: &impl MetaCrypter,
		response: filen_types::api::v3::file::versions::FileVersion<'_>,
	) -> Self {
		Self {
			bucket: response.bucket.into_owned(),
			region: response.region.into_owned(),
			chunks: response.chunks,
			size: response.size,
			metadata: FileMeta::blocking_from_encrypted(
				response.metadata,
				crypter,
				response.version,
			)
			.into_owned_cow(),
			timestamp: response.timestamp,
			uuid: response.uuid,
			stable_uuid: response.stable_uuid,
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedFile {
	pub(crate) uuid: Uuid,
	pub(crate) name: MaybeEncrypted<'static, str>,
	pub(crate) mime: MaybeEncrypted<'static, str>,
	pub(crate) size: u64,
	pub(crate) chunks: u64,
	pub(crate) region: String,
	pub(crate) bucket: String,
	pub(crate) version: FileEncryptionVersion,
	pub(crate) timestamp: DateTime<Utc>,
	pub(crate) file_key: FileKey,
	pub(crate) downloadable: bool,
}

impl LinkedFile {
	/// Whether the link owner allows downloading the file.
	pub fn downloadable(&self) -> bool {
		self.downloadable
	}

	pub(crate) fn blocking_from_response(
		file_key: FileKey,
		response: filen_types::api::v3::file::link::info::Response<'static>,
	) -> Result<Self, Error> {
		let meta_key = file_key.to_meta_key()?;
		let (name, mime, size) = blocking_join!(
			|| match meta_key.blocking_decrypt_meta(&response.name) {
				Ok(decrypted) => MaybeEncrypted::Decrypted(Cow::Owned(decrypted)),
				Err(_) => MaybeEncrypted::Encrypted(response.name.into_owned_cow()),
			},
			|| match meta_key.blocking_decrypt_meta(&response.mime) {
				Ok(decrypted) => MaybeEncrypted::Decrypted(Cow::Owned(decrypted)),
				Err(_) => MaybeEncrypted::Encrypted(response.mime.into_owned_cow()),
			},
			|| meta_key
				.blocking_decrypt_meta(&response.size)
				.map_err(Error::from)
				.and_then(
					|s| str::parse::<u64>(&s).map_err(|e| Error::custom_with_source(
						crate::ErrorKind::Conversion,
						e,
						Some("Failed to parse decrypted size string to u64")
					))
				)
		);

		Ok(Self {
			uuid: response.uuid,
			name,
			mime,
			size: size?,
			chunks: response.chunks,
			region: response.region.into_owned(),
			bucket: response.bucket.into_owned(),
			version: response.version,
			timestamp: response.timestamp,
			file_key,
			downloadable: response.download_btn,
		})
	}
}

impl HasFileInfo for LinkedFile {
	fn mime(&self) -> Option<&str> {
		match &self.mime {
			MaybeEncrypted::Decrypted(mime) => Some(mime.as_ref()),
			MaybeEncrypted::Encrypted(_) => None,
		}
	}

	fn created(&self) -> Option<DateTime<Utc>> {
		None
	}

	fn last_modified(&self) -> Option<DateTime<Utc>> {
		Some(self.timestamp)
	}

	fn size(&self) -> u64 {
		self.size
	}

	fn chunks(&self) -> u64 {
		self.chunks
	}

	fn key(&self) -> Option<&FileKey> {
		Some(&self.file_key)
	}
}

impl HasUUID for LinkedFile {
	fn uuid(&self) -> Uuid {
		self.uuid
	}
}

impl HasRemoteInfo for LinkedFile {
	fn favorited(&self) -> bool {
		false
	}

	fn timestamp(&self) -> DateTime<Utc> {
		self.timestamp
	}
}

impl HasRemoteFileInfo for LinkedFile {
	fn region(&self) -> &str {
		&self.region
	}

	fn bucket(&self) -> &str {
		&self.bucket
	}

	fn hash(&self) -> Option<Blake3Hash> {
		None
	}
}

impl HasMeta for LinkedFile {
	fn get_meta_string(&self) -> Option<Cow<'_, str>> {
		None
	}
}

impl HasName for LinkedFile {
	fn name(&self) -> Option<&str> {
		match &self.name {
			MaybeEncrypted::Decrypted(name) => Some(name),
			MaybeEncrypted::Encrypted(_) => None,
		}
	}
}

impl File for LinkedFile {}

impl PartialEq<RemoteFile> for LinkedFile {
	fn eq(&self, other: &RemoteFile) -> bool {
		self.uuid == other.uuid
			&& self.name() == other.name()
			&& self.mime() == other.mime()
			&& self.size == other.size()
			&& self.chunks == other.chunks
			&& self.region == other.region
			&& self.bucket == other.bucket
	}
}

// #[cfg_attr(feature = "uniffi", uniffi::export)]
// #[cfg_attr(
// 	all(target_family = "wasm", target_os = "unknown"),
// 	wasm_bindgen::prelude::wasm_bindgen
// )]
// impl LinkedFile {
// 	#[cfg_attr(feature = "uniffi", uniffi::method(name = "uuid"))]
// 	#[cfg_attr(
// 		all(target_family = "wasm", target_os = "unknown"),
// 		wasm_bindgen::prelude::wasm_bindgen(getter, js_name = "uuid")
// 	)]
// 	fn inner_uuid(&self) -> Uuid {
// 		self.uuid
// 	}

// 	#[cfg_attr(feature = "uniffi", uniffi::method(name = "size"))]
// 	#[cfg_attr(
// 		all(target_family = "wasm", target_os = "unknown"),
// 		wasm_bindgen::prelude::wasm_bindgen(getter, js_name = "size")
// 	)]
// 	fn inner_size(&self) -> u64 {
// 		self.size
// 	}
// }

// #[cfg(any(feature = "uniffi", all(target_family = "wasm", target_os = "unknown")))]
// #[cfg_attr(feature = "uniffi", uniffi::export)]
// #[cfg_attr(
// 	all(target_family = "wasm", target_os = "unknown"),
// 	wasm_bindgen::prelude::wasm_bindgen
// )]
// impl LinkedFile {
// 	#[cfg_attr(feature = "uniffi", uniffi::method(name = "name"))]
// 	#[cfg_attr(
// 		all(target_family = "wasm", target_os = "unknown"),
// 		wasm_bindgen::prelude::wasm_bindgen(getter, js_name = "name")
// 	)]
// 	fn name_clone(&self) -> Option<String> {
// 		self.name().map(|s| s.to_string())
// 	}

// 	#[cfg_attr(feature = "uniffi", uniffi::method(name = "mime"))]
// 	#[cfg_attr(
// 		all(target_family = "wasm", target_os = "unknown"),
// 		wasm_bindgen::prelude::wasm_bindgen(getter, js_name = "mime")
// 	)]
// 	fn mime_clone(&self) -> Option<String> {
// 		self.mime().map(|s| s.to_string())
// 	}
// }

#[cfg(test)]
mod tests {
	use crate::crypto::{shared::CreateRandom, v2};

	use super::*;

	/// A file link info response as the API sends it, with the metadata encrypted under
	/// `file_key` so `blocking_from_response` can decrypt it.
	fn link_info_response(
		file_key: FileKey,
		download_btn: bool,
	) -> filen_types::api::v3::file::link::info::Response<'static> {
		let meta_key = file_key.to_meta_key().unwrap();
		serde_json::from_value(serde_json::json!({
			"uuid": Uuid::new_v4(),
			"name": meta_key.blocking_encrypt_meta("a.txt"),
			"mime": meta_key.blocking_encrypt_meta("text/plain"),
			"size": meta_key.blocking_encrypt_meta("13"),
			"chunks": 1,
			"region": "de-1",
			"bucket": "filen-1",
			"version": 2,
			"timestamp": 1_700_000_000_000u64,
			"downloadBtn": download_btn,
		}))
		.unwrap()
	}

	#[test]
	fn linked_file_maps_download_btn_to_downloadable() {
		for download_btn in [true, false] {
			let file_key = FileKey::V2(v2::FileKey::generate());
			let linked = LinkedFile::blocking_from_response(
				file_key,
				link_info_response(file_key, download_btn),
			)
			.unwrap();
			assert_eq!(linked.name(), Some("a.txt"));
			assert_eq!(linked.downloadable(), download_btn);
		}
	}
}
