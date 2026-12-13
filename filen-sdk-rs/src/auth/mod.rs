use std::{
	borrow::Cow,
	fmt::{Debug, Display},
	num::{NonZeroU32, NonZeroUsize},
	str::FromStr,
	sync::{Arc, Mutex, Weak},
};

use base64::{Engine, prelude::BASE64_STANDARD};
use chrono::{DateTime, Utc};
use digest::{Digest, FixedOutput, Update};
use filen_macros::js_type;
use filen_types::{
	auth::{APIKey, AuthVersion, FileEncryptionVersion, FilenSDKConfig, MetaEncryptionVersion},
	crypto::{EncryptedMetaKey, EncryptedString, rsa::EncryptedPrivateKey},
	serde::{rsa::RsaDerPublicKey, str::SizedHexString},
};
use hmac::KeyInit;
use http::AuthClient;
use rsa::{PrivateKey, PublicKey};
use rsa::{pkcs1::EncodeRsaPublicKey, pkcs8::EncodePrivateKey};
use serde::Serialize;
use typenum::U256;

use crate::{
	api,
	auth::unauth::UnauthClient,
	connect::HeldTargets,
	crypto::{
		self,
		error::ConversionError,
		file::FileKey,
		rsa::HMACKey,
		shared::{CreateRandom, MetaCrypter},
		v2::{MasterKey, MasterKeys},
	},
	error::Error,
	fs::{HasUUID, dir::RootDirectory},
	runtime::do_cpu_intensive,
	sync::lock::ResourceLock,
};

#[cfg(any(
	not(all(target_family = "wasm", target_os = "unknown")),
	feature = "wasm-full"
))]
use crate::socket::{LockWaitSocket, WebSocketHandle};

pub mod http;
#[cfg(any(feature = "wasm-full", feature = "uniffi", feature = "napi"))]
pub mod js_impls;
pub mod shared_client;
pub mod unauth;
pub mod v1;
pub mod v2;
pub mod v3;

#[cfg(any(feature = "wasm-full", feature = "uniffi", feature = "napi"))]
pub use js_impls::JsClient;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MetaKey {
	V1(v2::MetaKey),
	V2(v2::MetaKey),
	V3(v3::MetaKey),
}

impl Serialize for MetaKey {
	fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
	where
		S: serde::Serializer,
	{
		match self {
			MetaKey::V1(key) | MetaKey::V2(key) => key.serialize(serializer),
			MetaKey::V3(key) => key.serialize(serializer),
		}
	}
}

impl MetaCrypter for MetaKey {
	fn blocking_decrypt_meta_into(
		&self,
		meta: &EncryptedString<'_>,
		out: Vec<u8>,
	) -> Result<String, (ConversionError, Vec<u8>)> {
		match self {
			MetaKey::V1(info) | MetaKey::V2(info) => info.blocking_decrypt_meta_into(meta, out),
			MetaKey::V3(info) => info.blocking_decrypt_meta_into(meta, out),
		}
	}

	fn blocking_encrypt_meta_into(&self, meta: &str, out: String) -> EncryptedString<'static> {
		match self {
			MetaKey::V1(info) | MetaKey::V2(info) => info.blocking_encrypt_meta_into(meta, out),
			MetaKey::V3(info) => info.blocking_encrypt_meta_into(meta, out),
		}
	}
}

impl MetaKey {
	pub(crate) fn from_str_and_version(
		s: &str,
		version: MetaEncryptionVersion,
	) -> Result<Self, ConversionError> {
		match version {
			MetaEncryptionVersion::V1 => Ok(MetaKey::V1(v2::MetaKey::from_str(s)?)),
			MetaEncryptionVersion::V2 => Ok(MetaKey::V2(v2::MetaKey::from_str(s)?)),
			MetaEncryptionVersion::V3 => Ok(MetaKey::V3(v3::MetaKey::from_str(s)?)),
		}
	}

	pub(crate) fn from_str_and_meta(
		key: &str,
		encrypted_meta: &EncryptedString<'_>,
	) -> Result<Self, ConversionError> {
		let key_version = if encrypted_meta.0.starts_with("U2FsdGVk") {
			MetaEncryptionVersion::V1
		} else if encrypted_meta.0.starts_with("002") {
			MetaEncryptionVersion::V2
		} else if encrypted_meta.0.starts_with("003") {
			MetaEncryptionVersion::V3
		} else {
			return Err(ConversionError::InvalidVersion(
				encrypted_meta.0.to_string(),
				vec![
					"V1 (starts with U2FsdGVk)".to_string(),
					"V2 (starts with 002)".to_string(),
					"V3 (starts with 003)".to_string(),
				],
			));
		};

		Self::from_str_and_version(key, key_version)
	}

	#[cfg(any(
		all(target_family = "wasm", target_os = "unknown"),
		feature = "uniffi",
		feature = "napi"
	))]
	pub(crate) fn version(&self) -> MetaEncryptionVersion {
		match self {
			MetaKey::V1(_) => MetaEncryptionVersion::V1,
			MetaKey::V2(_) => MetaEncryptionVersion::V2,
			MetaKey::V3(_) => MetaEncryptionVersion::V3,
		}
	}
}

impl std::fmt::Display for MetaKey {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			MetaKey::V1(key) | MetaKey::V2(key) => Display::fmt(key.as_ref(), f),
			MetaKey::V3(key) => Display::fmt(&key, f),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AuthInfo {
	V1(v2::AuthInfo),
	V2(v2::AuthInfo),
	V3(v3::AuthInfo),
}

impl Display for AuthInfo {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			AuthInfo::V1(info) | AuthInfo::V2(info) => {
				write!(f, "{}", info.master_keys.to_decrypted_string())
			}
			AuthInfo::V3(info) => Display::fmt(&info.dek, f),
		}
	}
}

impl AuthInfo {
	pub fn from_string_and_version(s: &str, version: u8) -> Result<Self, ConversionError> {
		match version {
			1 => Ok(AuthInfo::V1(v2::AuthInfo {
				master_keys: MasterKeys::from_decrypted_string(s)?,
			})),
			2 => Ok(AuthInfo::V2(v2::AuthInfo {
				master_keys: MasterKeys::from_decrypted_string(s)?,
			})),
			3 => Ok(AuthInfo::V3(v3::AuthInfo {
				dek: v3::MetaKey::from_str(s)?,
			})),
			_ => Err(ConversionError::InvalidVersion(
				version.to_string(),
				vec!["1".to_string(), "2".to_string(), "3".to_string()],
			)),
		}
	}
}

impl MetaCrypter for AuthInfo {
	fn blocking_decrypt_meta_into(
		&self,
		meta: &EncryptedString<'_>,
		out: Vec<u8>,
	) -> Result<String, (ConversionError, Vec<u8>)> {
		match self {
			AuthInfo::V1(info) | AuthInfo::V2(info) => info.blocking_decrypt_meta_into(meta, out),
			AuthInfo::V3(info) => info.blocking_decrypt_meta_into(meta, out),
		}
	}

	fn blocking_encrypt_meta_into(&self, meta: &str, out: String) -> EncryptedString<'static> {
		match self {
			AuthInfo::V1(info) | AuthInfo::V2(info) => info.blocking_encrypt_meta_into(meta, out),
			AuthInfo::V3(info) => info.blocking_encrypt_meta_into(meta, out),
		}
	}
}

fn make_master_key_string_from_keys(user_id: u64, keys: &[MasterKey]) -> Result<String, Error> {
	let mut iter = keys.iter().map(|k| {
		format!(
			"_VALID_FILEN_MASTERKEY_{}@{}_VALID_FILEN_MASTERKEY_",
			k.as_ref(),
			user_id
		)
	});
	let first = iter.next().ok_or_else(|| {
		Error::custom(
			crate::ErrorKind::InvalidState,
			"Account has no master keys to export",
		)
	})?;
	Ok(iter.fold(first, |acc, x| format!("{}|{}", acc, x)))
}

impl AuthInfo {
	pub fn convert_into_exportable(&self, user_id: u64) -> Result<String, Error> {
		let exported_keys_string = match self {
			AuthInfo::V1(info) | AuthInfo::V2(info) => {
				make_master_key_string_from_keys(user_id, &info.master_keys.0)?
			}
			AuthInfo::V3(_) => {
				return Err(Error::custom(
					crate::ErrorKind::InvalidState,
					"Exporting master keys is not supported for V3 accounts",
				));
			}
		};
		let encoded = BASE64_STANDARD.encode(exported_keys_string);
		Ok(encoded)
	}
}

pub struct Client {
	email: String,
	pub(crate) user_id: u64,

	root_dir: RootDirectory,

	auth_info: std::sync::RwLock<Arc<AuthInfo>>,
	file_encryption_version: FileEncryptionVersion,
	meta_encryption_version: MetaEncryptionVersion,

	public_key: PublicKey,
	private_key: Arc<PrivateKey>,
	pub(crate) hmac_key: HMACKey,

	http_client: Arc<AuthClient>,

	pub(crate) drive_lock: tokio::sync::RwLock<Option<Weak<ResourceLock>>>,
	/// Directories' links and shares, looked up during the current hold of the drive lock.
	pub(crate) held_targets: Mutex<HeldTargets>,
	pub(crate) notes_lock: tokio::sync::RwLock<Option<Weak<ResourceLock>>>,
	pub(crate) chats_lock: tokio::sync::RwLock<Option<Weak<ResourceLock>>>,
	pub(crate) auth_lock: tokio::sync::RwLock<Option<Weak<ResourceLock>>>,

	pub open_file_semaphore: tokio::sync::Semaphore,

	#[cfg(any(
		not(all(target_family = "wasm", target_os = "unknown")),
		feature = "wasm-full"
	))]
	pub(crate) socket_handle: std::sync::Mutex<WebSocketHandle>,
	/// Whether a contended lock wait opens the socket for the lock announcements.
	#[cfg(any(
		not(all(target_family = "wasm", target_os = "unknown")),
		feature = "wasm-full"
	))]
	pub(crate) lock_wait_socket: LockWaitSocket,

	/// The cache configuration + a weak reference to the live cache worker (see
	/// [`Client::add_sync_root`]). A tokio `Mutex` because it is held across the worker
	/// spawn/join awaits to serialize them.
	#[cfg(feature = "cache")]
	pub(crate) cache_slot: tokio::sync::Mutex<crate::cache::CacheSlot>,

	// Fetched lazily: None = not fetched yet, Some(None) = fetched and the user has none.
	#[allow(clippy::option_option)]
	nickname: std::sync::RwLock<Option<Option<Arc<str>>>>,
	// Same three states as `nickname`.
	#[allow(clippy::option_option)]
	avatar_url: std::sync::RwLock<Option<Option<Arc<str>>>>,
}

impl PartialEq for Client {
	fn eq(&self, other: &Self) -> bool {
		self.email == other.email
			&& self.root_dir == other.root_dir
			&& *self.auth_info.read().unwrap_or_else(|e| e.into_inner())
				== *other.auth_info.read().unwrap_or_else(|e| e.into_inner())
			&& self.file_encryption_version == other.file_encryption_version
			&& self.meta_encryption_version == other.meta_encryption_version
			&& self.public_key == other.public_key
			&& self.private_key == other.private_key
			&& self.hmac_key == other.hmac_key
			&& *self.get_api_key() == *other.get_api_key()
	}
}

impl Eq for Client {}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
#[js_type(import, export, wasm_all, no_ser, no_deser, napi)]
pub struct StringifiedClient {
	pub email: String,
	pub user_id: u64,
	pub root_uuid: String,
	pub auth_info: String,
	pub private_key: String,
	pub api_key: String,
	pub auth_version: u8,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "number")
	)]
	#[serde(default)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub max_parallel_requests: Option<u32>,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "number")
	)]
	#[serde(default)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub max_io_memory_usage: Option<u32>,
}

impl From<FilenSDKConfig> for StringifiedClient {
	fn from(value: FilenSDKConfig) -> Self {
		StringifiedClient {
			email: value.email,
			user_id: value.user_id,
			root_uuid: value.base_folder_uuid,
			auth_info: value.master_keys.join("|"),
			private_key: value.private_key,
			api_key: value.api_key,
			auth_version: value.auth_version as u8,
			max_parallel_requests: None,
			max_io_memory_usage: None,
		}
	}
}

impl Client {
	pub fn get_unauthed(&self) -> UnauthClient {
		self.http_client.to_unauthed()
	}

	pub(crate) fn unauthed(&self) -> &UnauthClient {
		&self.http_client.unauthed
	}

	/// [`UnauthClient::health`], through this client's connections.
	pub async fn health(&self) -> Result<(), Error> {
		self.unauthed().health().await
	}

	pub(crate) fn client(&self) -> &AuthClient {
		&self.http_client
	}

	/// The thumbnail policy and decode gate shared by every client descended from the same
	/// `UnauthClient`.
	pub fn thumbnails(&self) -> &crate::auth::http::ThumbnailConfig {
		self.unauthed().thumbnails()
	}

	/// The archive settings in effect (after clamping): codec memory and jobs at once.
	/// Shared, with the job gate, by every client descended from the same `UnauthClient`.
	#[cfg(feature = "archive")]
	pub fn archives(&self) -> &crate::fs::archive::ArchiveConfig {
		self.client().state().archives()
	}

	pub(crate) fn arc_client(&self) -> Arc<AuthClient> {
		self.http_client.clone()
	}

	#[cfg(any(
		not(all(target_family = "wasm", target_os = "unknown")),
		feature = "wasm-full"
	))]
	pub(crate) fn arc_client_ref(&self) -> &Arc<AuthClient> {
		&self.http_client
	}

	pub async fn get_avatar_url(&self) -> Option<Arc<str>> {
		if let Some(cached) = self
			.avatar_url
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.clone()
		{
			return cached;
		}
		let resp = api::v3::user::info::get(self.client()).await.ok()?;
		let avatar_url = resp.avatar_url.map(Arc::from);

		*self.avatar_url.write().unwrap_or_else(|e| e.into_inner()) = Some(avatar_url.clone());
		avatar_url
	}

	pub async fn get_nick_name(&self) -> Option<Arc<str>> {
		if let Some(cached) = self
			.nickname
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.clone()
		{
			return cached;
		}
		let resp = api::v3::user::account::get(self.client()).await.ok()?;
		let nick_name = resp.nick_name.map(Arc::from);

		*self.nickname.write().unwrap_or_else(|e| e.into_inner()) = Some(nick_name.clone());
		nick_name
	}

	pub(crate) fn update_nickname(&self, new_nickname: Option<String>) {
		*self.nickname.write().unwrap_or_else(|e| e.into_inner()) =
			Some(new_nickname.map(Arc::from));
	}

	pub(crate) fn update_avatar_url(&self, new_avatar_url: Option<String>) {
		*self.avatar_url.write().unwrap_or_else(|e| e.into_inner()) =
			Some(new_avatar_url.map(Arc::from));
	}

	pub fn crypter(&self) -> Arc<impl MetaCrypter + 'static> {
		self.auth_info
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.clone()
	}

	pub fn private_key(&self) -> &PrivateKey {
		&self.private_key
	}

	pub fn arc_private_key(&self) -> Arc<PrivateKey> {
		self.private_key.clone()
	}

	pub fn public_key(&self) -> &PublicKey {
		&self.public_key
	}

	pub fn hash_name(&self, name: &str) -> String {
		match self
			.auth_info
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
		{
			AuthInfo::V1(_) | AuthInfo::V2(_) => v2::hash_name(name).to_string(),
			AuthInfo::V3(_) => v3::hash_name(name, &self.hmac_key).to_string(),
		}
	}

	pub fn root(&self) -> &RootDirectory {
		&self.root_dir
	}

	pub fn email(&self) -> &str {
		&self.email
	}

	pub fn file_encryption_version(&self) -> FileEncryptionVersion {
		self.file_encryption_version
	}

	pub fn meta_encryption_version(&self) -> MetaEncryptionVersion {
		self.meta_encryption_version
	}

	pub fn auth_version(&self) -> AuthVersion {
		match self
			.auth_info
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
		{
			AuthInfo::V1(_) => AuthVersion::V1,
			AuthInfo::V2(_) => AuthVersion::V2,
			AuthInfo::V3(_) => AuthVersion::V3,
		}
	}

	pub fn make_file_key(&self) -> FileKey {
		match self
			.auth_info
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
		{
			AuthInfo::V1(_) | AuthInfo::V2(_) => FileKey::V2(v2::generate_file_key()),
			AuthInfo::V3(_) => FileKey::V3(v3::generate_file_key()),
		}
	}

	pub(crate) fn make_meta_key(&self) -> MetaKey {
		match self
			.auth_info
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
		{
			AuthInfo::V1(_) | AuthInfo::V2(_) => MetaKey::V2(v2::MetaKey::generate()),
			AuthInfo::V3(_) => MetaKey::V3(v3::MetaKey::generate()),
		}
	}

	pub(crate) fn get_meta_key_from_str(
		&self,
		decrypted_key_str: &str,
	) -> Result<MetaKey, ConversionError> {
		let mut meta_version = self.meta_encryption_version();
		if meta_version == MetaEncryptionVersion::V3
			&& (hex::check(decrypted_key_str).is_err() || decrypted_key_str.len() != 64)
		{
			meta_version = MetaEncryptionVersion::V2;
		}

		match meta_version {
			MetaEncryptionVersion::V1 | MetaEncryptionVersion::V2 => {
				Ok(MetaKey::V2(v2::MetaKey::from_str(decrypted_key_str)?))
			}
			MetaEncryptionVersion::V3 => Ok(MetaKey::V3(v3::MetaKey::from_str(decrypted_key_str)?)),
		}
	}

	pub(crate) async fn decrypt_meta_key(
		&self,
		key_str: &EncryptedMetaKey<'_>,
	) -> Result<MetaKey, ConversionError> {
		let decrypted_str = self.crypter().decrypt_meta(&key_str.0).await?;
		self.get_meta_key_from_str(&decrypted_str)
	}

	pub(crate) async fn encrypt_meta_key(&self, key: &MetaKey) -> EncryptedMetaKey<'static> {
		EncryptedMetaKey(match key {
			MetaKey::V1(_) => {
				unimplemented!("V1 encryption is not supported in this version of the SDK")
			}
			MetaKey::V2(key) => self.crypter().encrypt_meta(key.as_ref()).await,
			MetaKey::V3(key) => self.crypter().encrypt_meta(&key.to_str()).await,
		})
	}

	pub fn to_sdk_config(&self) -> FilenSDKConfig {
		FilenSDKConfig {
			email: self.email.clone(),
			password: "".to_string(), // we should not be storing passwords in the client
			two_factor_code: "".to_string(),
			master_keys: match self
				.auth_info
				.read()
				.unwrap_or_else(|e| e.into_inner())
				.as_ref()
			{
				AuthInfo::V1(info) | AuthInfo::V2(info) => info
					.master_keys
					.to_decrypted_string()
					.split('|')
					.fold(Vec::new(), |mut acc, key| {
						acc.push(key.to_string());
						acc
					}),
				AuthInfo::V3(info) => vec![info.dek.to_string()],
			},
			api_key: self
				.http_client
				.api_key()
				.read()
				.unwrap_or_else(|e| e.into_inner())
				.to_string(),
			private_key: BASE64_STANDARD
				.encode(self.private_key.to_pkcs8_der().unwrap().as_bytes()),
			public_key: BASE64_STANDARD.encode(self.public_key.to_pkcs1_der().unwrap().as_bytes()),
			auth_version: self.auth_version(),
			base_folder_uuid: self.root_dir.uuid().to_string(),
			user_id: self.user_id,
			metadata_cache: false,
			tmp_path: "".to_string(), // ?
			connect_to_socket: false,
		}
	}

	pub async fn set_request_rate_limit(&self, requests_per_second: NonZeroU32) {
		self.client()
			.set_request_rate_limit(requests_per_second)
			.await;
	}

	/// How many file chunks upload or download at once from now on, at least 1 (0 counts as 1),
	/// clamped as `ClientConfig::with_concurrency` is; other requests keep their 4 places more.
	/// Every client descended from the same `UnauthClient` shares the limit and sees the change.
	///
	/// Nothing in flight is cancelled. Growing takes effect at once. Shrinking below the chunks in
	/// flight lets them finish and starts no new one until fewer than the new limit run. Jobs fan
	/// out to the width in effect when they start, so one already running keeps its width, but
	/// its chunks still go through the new limit.
	///
	/// Call it within the SDK's runtime: a shrink below what is in flight takes the places back
	/// on a task of its own.
	pub fn set_concurrency(&self, concurrency: usize) {
		self.client().state().set_concurrency(concurrency);
	}

	/// The file-IO memory budget, in bytes, from now on: what chunks being uploaded, downloaded
	/// or read ahead may hold at once. A budget construction would reject (below one full chunk;
	/// with `http-provider`, below two) is rejected with
	/// [`ErrorKind::InvalidState`](crate::ErrorKind::InvalidState) and the budget stays as it
	/// was. Every client descended from the same `UnauthClient` shares the budget and sees the
	/// change.
	///
	/// Nothing in flight is cancelled, and nothing gives up memory it holds. Growing takes effect
	/// at once. Shrinking below what is held hands out no more until less than the new budget is
	/// held. Streams and archives size their read-ahead against the budget in effect when they
	/// start.
	pub fn set_file_io_memory_budget(&self, budget: usize) -> Result<(), Error> {
		self.client().state().set_file_io_memory_budget(budget)
	}

	/// How many files upload or download at once from now on, `None` for no limit (see
	/// [`ClientConfig::with_max_concurrent_files`](http::ClientConfig::with_max_concurrent_files)).
	/// Every client descended from the same `UnauthClient` shares the limit and sees the change.
	///
	/// Nothing in flight is stopped. Raised, the files waiting start at once; lowered, the files
	/// moving finish and none starts until fewer than the new limit move. Directory downloads and
	/// sync passes have up to as many files under way as chunks transfer at once, directory
	/// uploads up to 64; of those, a file waiting for its place has opened nothing and holds no
	/// memory, and starts the moment the limit lets it go.
	pub fn set_max_concurrent_files(&self, max: Option<NonZeroUsize>) {
		self.client().state().set_max_concurrent_files(max);
	}

	/// How many files upload or download at once, `None` for no limit, as last set.
	pub fn max_concurrent_files(&self) -> Option<NonZeroUsize> {
		self.client().state().file_slots().cap()
	}

	/// Upload limits below 16 KB/s are clamped up to 16 KB/s, the upload chunking granularity. On
	/// the web a chunk goes out whole, so the limits hold on average over chunks.
	pub async fn set_bandwidth_limits(
		&self,
		upload_kbps: Option<NonZeroU32>,
		download_kbps: Option<NonZeroU32>,
	) {
		self.client()
			.set_bandwidth_limits(upload_kbps, download_kbps)
			.await;
	}

	pub async fn generate_2fa_secret(&self) -> Result<TwoFASecret, Error> {
		let resp = api::v3::user::settings::get(self.client()).await?;

		// Guard on the authoritative enabled flag, not on key emptiness: get_user_info masks the
		// same twoFactorKey via two_factor_enabled, so if the server ever returns a non-empty key
		// while 2FA is enabled, keying on emptiness would hand back the LIVE TOTP secret as a fresh
		// setup secret.
		if resp.two_factor_enabled {
			return Err(Error::custom(
				crate::ErrorKind::InvalidState,
				"2FA is already enabled for this account, cannot generate new secret",
			));
		}

		Ok(TwoFASecret::new(
			resp.two_factor_key.into_owned(),
			&resp.email,
		))
	}

	/// Enables 2FA for the account. Returns the recovery key which must be stored safely.
	pub async fn enable_2fa(&self, current_2fa_code: &str) -> Result<String, Error> {
		let _lock = self.lock_auth().await?;
		let resp = api::v3::user::two_fa::enable::post(
			self.client(),
			&api::v3::user::two_fa::enable::Request {
				code: Cow::Borrowed(current_2fa_code),
			},
		)
		.await?;

		Ok(resp.recovery_key.into_owned())
	}

	pub async fn disable_2fa(&self, current_2fa_code: &str) -> Result<(), Error> {
		let _lock = self.lock_auth().await?;
		api::v3::user::two_fa::disable::post(
			self.client(),
			&api::v3::user::two_fa::disable::Request {
				code: Cow::Borrowed(current_2fa_code),
			},
		)
		.await?;
		Ok(())
	}

	pub async fn delete_account(&self, two_factor_code: &str) -> Result<(), Error> {
		api::v3::user::delete::post(
			self.client(),
			&api::v3::user::delete::Request {
				two_factor_key: Cow::Borrowed(two_factor_code),
			},
		)
		.await?;
		Ok(())
	}

	/// Changes the account's password and takes the API key and master keys it issues.
	pub async fn change_password(
		&self,
		current_password: &str,
		new_password: &str,
	) -> Result<(), Error> {
		let lock = self.lock_auth().await?;
		let auth_info_resp = api::v3::auth::info::post(
			self.unauthed(),
			&api::v3::auth::info::Request {
				email: Cow::Borrowed(&self.email),
			},
		)
		.await?;

		let auth_info = (**self.auth_info.read().unwrap_or_else(|e| e.into_inner())).clone();
		let new_salt: SizedHexString<U256> = rand::random::<[u8; 256]>().into();
		let (mut master_keys, current_derived, new_master_key, new_derive, auth_version) =
			match auth_info {
				AuthInfo::V1(info) => {
					let (new_master_key, new_derive) =
						crypto::v1::derive_password_and_mk(new_password.as_bytes())?;
					(
						info.master_keys,
						crypto::v1::derive_password_and_mk(current_password.as_bytes())?.1,
						new_master_key,
						new_derive,
						AuthVersion::V1,
					)
				}
				AuthInfo::V2(info) => {
					// Run the PBKDF2 derivations off the async runtime, matching change_email: on
					// wasm the single commander thread would otherwise freeze every concurrent SDK
					// task (sockets, transfers) for the duration of the derive.
					let (new_master_key, new_derive) = do_cpu_intensive(|| {
						crypto::v2::derive_password_and_mk(
							new_password.as_bytes(),
							(*new_salt.to_str()).as_bytes(),
						)
					})
					.await?;
					let current_derived = do_cpu_intensive(|| {
						crypto::v2::derive_password_and_mk(
							current_password.as_bytes(),
							auth_info_resp.salt.as_bytes(),
						)
					})
					.await?
					.1;
					(
						info.master_keys,
						current_derived,
						new_master_key,
						new_derive,
						AuthVersion::V2,
					)
				}
				AuthInfo::V3(_) => {
					return Err(Error::custom(
						crate::ErrorKind::InvalidState,
						"Changing password is not supported for V3 accounts",
					));
				}
			};

		master_keys.0.insert(0, new_master_key);
		let private_key_encrypted =
			crypto::rsa::encrypt_private_key(&self.private_key, &master_keys).await?;

		let encrypted = master_keys.to_encrypted().await;

		// The session's master-key chain goes up extended, after derivations that can take long:
		// once the lease is lost, another client may be changing the password meanwhile.
		lock.confirm().await?;
		let resp = api::v3::user::settings::password::change::post(
			self.client(),
			&api::v3::user::settings::password::change::Request {
				current_password: current_derived,
				password: new_derive,
				auth_version,
				salt: new_salt,
				master_keys: encrypted,
			},
		)
		.await?;

		let new_auth_info = match auth_version {
			AuthVersion::V1 => AuthInfo::V1(v2::AuthInfo { master_keys }),
			AuthVersion::V2 => AuthInfo::V2(v2::AuthInfo { master_keys }),
			AuthVersion::V3 => unreachable!("checked above"),
		};
		self.apply_password_change(resp.new_api_key, new_auth_info, private_key_encrypted)
			.await;
		Ok(())
	}

	/// Takes a changed password's credentials, then re-encrypts the private key under the new
	/// master key. A failure there is only logged: the change already took effect, and the
	/// previous master key, which the chain keeps, still decrypts the stored private key.
	async fn apply_password_change(
		&self,
		api_key: APIKey<'static>,
		auth_info: AuthInfo,
		private_key: EncryptedPrivateKey<'static>,
	) {
		// The chain before the API key: a snapshot taken in between then pairs the new chain
		// with the old key, never the new key with the old chain.
		{
			let mut write_lock = self.auth_info.write().unwrap_or_else(|e| e.into_inner());
			*write_lock = Arc::new(auth_info);
			self.auth_info.clear_poison();
		}
		*self
			.client()
			.api_key()
			.write()
			.unwrap_or_else(|e| e.into_inner()) = api_key;

		if let Err(error) = api::v3::user::key_pair::update::post(
			self.client(),
			&api::v3::user::key_pair::update::Request {
				public_key: RsaDerPublicKey(Cow::Borrowed(&self.public_key)),
				private_key,
			},
		)
		.await
		{
			tracing::warn!(
				"password changed, but the private key stays encrypted under the previous master \
				 key: {error}"
			);
		}
	}

	pub async fn export_master_keys(&self) -> Result<String, Error> {
		let exportable = self
			.auth_info
			.read()
			.unwrap_or_else(|e| e.into_inner())
			.as_ref()
			.convert_into_exportable(self.user_id)?;
		api::v3::user::did_export_master_keys::post(self.client())
			.await
			.map(|_| exportable)
	}

	pub async fn change_email(&self, password: &str, new_email: &str) -> Result<(), Error> {
		let lock = self.lock_auth().await?;
		let auth_info = (**self.auth_info.read().unwrap_or_else(|e| e.into_inner())).clone();

		let (derived_password, auth_version) = match auth_info {
			AuthInfo::V1(_) => (
				crypto::v1::derive_password_and_mk(password.as_bytes())?.1,
				AuthVersion::V1,
			),
			AuthInfo::V2(_) => {
				let auth_info_resp = api::v3::auth::info::post(
					self.unauthed(),
					&api::v3::auth::info::Request {
						email: Cow::Borrowed(&self.email),
					},
				)
				.await?;

				(
					do_cpu_intensive(|| {
						crypto::v2::derive_password_and_mk(
							password.as_bytes(),
							auth_info_resp.salt.as_bytes(),
						)
						.map(|(_, derived)| derived)
					})
					.await?,
					AuthVersion::V2,
				)
			}
			AuthInfo::V3(_) => {
				return Err(Error::custom(
					crate::ErrorKind::InvalidState,
					"Changing email is not supported for V3 accounts",
				));
			}
		};

		// after the derivation, which can take long
		lock.confirm().await?;
		api::v3::user::settings::email::change::post(
			self.client(),
			&api::v3::user::settings::email::change::Request {
				email: Cow::Borrowed(new_email),
				password: derived_password,
				auth_version,
			},
		)
		.await
	}
}

#[js_type(export)]
pub struct TwoFASecret {
	secret: String,
	url: String,
}

impl TwoFASecret {
	pub fn new(secret: String, email: &str) -> Self {
		Self {
			url: format!(
				"otpauth://totp/Filen:{}?secret={}&issuer=Filen&digits=6&period=30",
				urlencoding::encode(email),
				secret
			),
			secret,
		}
	}
}

impl TwoFASecret {
	pub fn secret(&self) -> &str {
		&self.secret
	}

	pub fn url(&self) -> &str {
		&self.url
	}

	pub fn make_totp_code(&self, for_time: DateTime<Utc>) -> Result<String, Error> {
		let decoded_secret =
			base32::decode(base32::Alphabet::Rfc4648 { padding: false }, &self.secret).ok_or_else(
				|| {
					Error::custom(
						crate::ErrorKind::Conversion,
						"Failed to decode 2FA secret from base32",
					)
				},
			)?;

		let mut mac = hmac::Hmac::<sha1::Sha1>::new_from_slice(&decoded_secret).map_err(|_| {
			Error::custom(
				crate::ErrorKind::Conversion,
				format!(
					"Failed to create HMAC instance for TOTP generation (invalid key length: {})",
					decoded_secret.len()
				),
			)
		})?;

		let counter = for_time.timestamp() / 30;
		mac.update(&counter.to_be_bytes());
		let hash = mac.finalize_fixed();
		let offset = (hash[hash.len() - 1] & 0x0f) as usize;
		let code = ((hash[offset] & 0x7f) as u32) << 24
			| (hash[offset + 1] as u32) << 16
			| (hash[offset + 2] as u32) << 8
			| (hash[offset + 3] as u32);

		Ok(format!("{:06}", code % 1_000_000))
	}
}

impl Client {
	pub fn to_stringified(&self) -> StringifiedClient {
		let auth_info = self.auth_info.read().unwrap_or_else(|e| e.into_inner());
		StringifiedClient {
			email: self.email.clone(),
			user_id: self.user_id,
			root_uuid: self.root_dir.uuid().to_string(),
			auth_info: auth_info.to_string(),
			private_key: BASE64_STANDARD
				.encode(self.private_key.to_pkcs8_der().unwrap().as_bytes()),
			api_key: self.get_api_key().to_string(),
			auth_version: match **auth_info {
				AuthInfo::V1(_) => 1,
				AuthInfo::V2(_) => 2,
				AuthInfo::V3(_) => 3,
			},
			max_parallel_requests: None,
			max_io_memory_usage: None,
		}
	}
}

impl std::fmt::Debug for Client {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Client")
			.field("email", &self.email)
			.field("root_dir", &self.root_dir)
			.field("auth_info", &self.auth_info)
			.field("file_encryption_version", &self.file_encryption_version)
			.field("meta_encryption_version", &self.meta_encryption_version)
			.field(
				"public_key",
				&hex::encode(sha2::Sha256::digest(
					self.public_key.to_pkcs1_der().unwrap(),
				)),
			)
			.field(
				"private_key",
				&hex::encode(sha2::Sha256::digest(
					self.private_key.to_pkcs8_der().unwrap().as_bytes(),
				)),
			)
			.field("hmac_key", &self.hmac_key)
			.finish()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn auth_info_from_unknown_version_errs() {
		for version in [0u8, 4, 200, u8::MAX] {
			assert!(matches!(
				AuthInfo::from_string_and_version("irrelevant", version),
				Err(ConversionError::InvalidVersion(..))
			));
		}
	}

	#[test]
	fn from_stringified_with_unknown_auth_version_errs() {
		let unauth = UnauthClient::from_config(http::ClientConfig::default()).unwrap();
		let stringified = StringifiedClient {
			email: "test@example.com".to_string(),
			user_id: 1,
			root_uuid: "00000000-0000-0000-0000-000000000000".to_string(),
			auth_info: "irrelevant".to_string(),
			private_key: String::new(),
			api_key: String::new(),
			auth_version: 200,
			max_parallel_requests: None,
			max_io_memory_usage: None,
		};
		assert!(unauth.from_stringified(stringified).is_err());
	}

	// On an offline client every request fails, so the call fails at its first request: the
	// auth lock's acquisition, taken before the password is derived and the change posted.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test(start_paused = true)]
	async fn change_email_takes_the_lock_first() {
		let error = unauth::test_support::offline_client()
			.change_email("password", "new@example.com")
			.await
			.unwrap_err();
		assert!(
			unauth::test_support::is_lock_request_failure(&error),
			"{error}"
		);
	}

	#[test]
	fn v3_auth_info_is_not_exportable() {
		let auth_info = AuthInfo::V3(v3::AuthInfo {
			dek: v3::MetaKey::generate(),
		});
		assert!(auth_info.convert_into_exportable(1).is_err());
	}

	#[test]
	fn two_factor_codes_match_the_rfc_6238_sha1_vectors() {
		// `12345678901234567890`, the SHA-1 seed of the RFC 6238 test vectors, in base32
		let secret = TwoFASecret::new(
			"GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ".to_string(),
			"user@example.com",
		);
		// the last six digits of the RFC 6238 test vectors
		for (timestamp, code) in [
			(59, "287082"),
			(1111111109, "081804"),
			(1234567890, "005924"),
		] {
			let time = DateTime::from_timestamp(timestamp, 0).expect("a timestamp in range");
			assert_eq!(secret.make_totp_code(time).unwrap(), code);
		}
	}

	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	mod password_change {
		use std::sync::{Arc, Mutex};

		use tracing::{Level, Subscriber};
		use tracing_subscriber::{
			layer::{Context, Layer, SubscriberExt},
			registry,
		};

		use super::*;

		/// Records the level and target of every event.
		struct Events(Arc<Mutex<Vec<(Level, String)>>>);

		impl<S: Subscriber> Layer<S> for Events {
			fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
				let metadata = event.metadata();
				self.0
					.lock()
					.expect("no test thread panics holding it")
					.push((*metadata.level(), metadata.target().to_owned()));
			}
		}

		// On an offline client the private key's upload fails: the client still takes the new
		// API key and master keys, the private key as stored before still decrypts with them,
		// and the failure is logged here, apart from the request's own log line.
		#[tokio::test(start_paused = true)]
		async fn a_failed_private_key_upload_keeps_the_new_credentials() {
			let events = Arc::new(Mutex::new(Vec::new()));
			let _subscriber =
				tracing::subscriber::set_default(registry().with(Events(Arc::clone(&events))));
			let client = unauth::test_support::offline_client();
			let old_auth_info = client.auth_info.read().unwrap().clone();
			let stored_private_key =
				crypto::rsa::encrypt_private_key(&client.private_key, &*old_auth_info)
					.await
					.unwrap();
			let auth_info = AuthInfo::from_string_and_version(
				&format!("{}|{}", "f".repeat(64), old_auth_info),
				2,
			)
			.unwrap();
			let expected_auth_info = auth_info.to_string();
			let private_key = crypto::rsa::encrypt_private_key(&client.private_key, &auth_info)
				.await
				.unwrap();

			client
				.apply_password_change(
					APIKey(Cow::Borrowed("rotated-api-key")),
					auth_info,
					private_key,
				)
				.await;

			let stringified = client.to_stringified();
			assert_eq!(stringified.api_key, "rotated-api-key");
			assert_eq!(stringified.auth_info, expected_auth_info);
			let new_auth_info = client.auth_info.read().unwrap().clone();
			assert!(
				crypto::rsa::get_key_pair(
					client.public_key.clone(),
					&stored_private_key,
					&*new_auth_info,
				)
				.await
				.is_ok()
			);
			let events = events.lock().unwrap();
			assert!(
				events
					.iter()
					.any(|(level, target)| *level == Level::WARN && target == "filen_sdk_rs::auth"),
				"{events:?}"
			);
		}
	}
}

// Also compiled for the sync engine's benchmark harness (`sync_engine::bench`), which opens real
// engines with no account behind them. A shipping build has neither the harness nor this module.
#[cfg(any(test, all(feature = "sync-engine", feature = "bench-internals")))]
pub(crate) mod test_support {
	use base64::{Engine, prelude::BASE64_STANDARD};
	use rsa::{PrivateKey, pkcs8::EncodePrivateKey};

	#[cfg(any(
		not(all(target_family = "wasm", target_os = "unknown")),
		feature = "wasm-full"
	))]
	use super::LockWaitSocket;
	use super::{Client, StringifiedClient, http::ClientConfig, unauth::UnauthClient};

	/// A client with no account and no network behind it, for tests and benchmarks that build
	/// files, keys, writers or sync engines but never send a request.
	///
	/// 1024 bits, the smallest key rsa generates, because the key only has to parse:
	/// `from_stringified` derives a public key and an HMAC key from it, and a 2048-bit key would
	/// cost each test half a second to generate.
	pub(crate) fn offline_client() -> Client {
		offline_client_with_root("00000000-0000-0000-0000-000000000000")
	}

	/// [`offline_client`] for the account whose root folder is `root_uuid`, for a test that needs
	/// two accounts.
	pub(crate) fn offline_client_with_root(root_uuid: &str) -> Client {
		let private_key =
			PrivateKey::new(&mut rand::rng(), 1024).expect("generating a throwaway RSA key");
		let client = UnauthClient::from_config(ClientConfig::default())
			.expect("building an unauthenticated client makes no network call")
			.from_stringified(StringifiedClient {
				email: "offline@example.invalid".to_owned(),
				user_id: 1,
				root_uuid: root_uuid.to_owned(),
				auth_info: "0".repeat(64),
				private_key: BASE64_STANDARD.encode(
					private_key
						.to_pkcs8_der()
						.expect("a freshly generated key encodes")
						.as_bytes(),
				),
				api_key: String::new(),
				auth_version: 2,
				max_parallel_requests: None,
				max_io_memory_usage: None,
			})
			.expect("the offline credentials parse");
		without_lock_wait_socket(client)
	}

	/// [`offline_client`], whose lock waits open the socket as a signed-in client's do, for a
	/// test that seeds the socket task the waits talk to.
	#[cfg(all(
		test,
		any(
			not(all(target_family = "wasm", target_os = "unknown")),
			feature = "wasm-full"
		)
	))]
	pub(crate) fn offline_client_opening_lock_wait_socket() -> Client {
		Client {
			lock_wait_socket: LockWaitSocket::Opens,
			..offline_client()
		}
	}

	/// `client`, whose lock waits never open the socket: a client with no server behind it must
	/// not connect to the real one when a test scripts a refused lock poll.
	pub(crate) fn without_lock_wait_socket(client: Client) -> Client {
		#[cfg(any(
			not(all(target_family = "wasm", target_os = "unknown")),
			feature = "wasm-full"
		))]
		let client = Client {
			lock_wait_socket: LockWaitSocket::Never,
			..client
		};
		client
	}
}
