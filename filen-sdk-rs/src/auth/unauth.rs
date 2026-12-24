use std::{
	borrow::Cow,
	str::FromStr,
	sync::{Arc, RwLock},
};

use base64::{Engine, prelude::BASE64_STANDARD};
use filen_types::{
	auth::{APIKey, AuthVersion, FileEncryptionVersion, MetaEncryptionVersion},
	fs::Uuid,
	serde::{rsa::RsaDerPublicKey, str::SizedHexString},
	traits::CowHelpers,
};
use rsa::{PrivateKey, PublicKey, pkcs8::DecodePrivateKey};

#[cfg(any(
	not(all(target_family = "wasm", target_os = "unknown")),
	feature = "wasm-full"
))]
use crate::socket::{LockWaitSocket, WebSocketHandle};
use crate::{
	Error, api,
	auth::{
		AuthInfo, Client, StringifiedClient,
		http::{AuthClient, ClientConfig, SharedClientState},
	},
	consts::{
		NEW_ACCOUNT_AUTH_VERSION, RSA_KEY_SIZE, V2FILE_ENCRYPTION_VERSION,
		V2META_ENCRYPTION_VERSION,
	},
	crypto::{
		self,
		error::ConversionError,
		rsa::HMACKey,
		v2::{MasterKey, MasterKeys},
	},
	fs::dir::RootDirectory,
};

#[cfg(feature = "http-provider")]
use {crate::http_provider::HttpProviderHandle, std::sync::Weak, tokio::sync::Mutex};

use super::{v1, v2, v3};

#[cfg_attr(feature = "uniffi", derive(uniffi::Object))]
#[derive(Clone)]
pub struct UnauthClient {
	pub(crate) state: SharedClientState,
	pub(crate) reqwest_client: reqwest::Client,
	/// What chunks of a transfer go out on: natively a client without a read timeout, whose
	/// timers are the transfer's own.
	pub(crate) transfer_client: reqwest::Client,
	/// How the websocket connects: the same TLS configuration as `reqwest_client`, and the
	/// system's proxy.
	#[cfg(platform_net)]
	pub(crate) socket_transport: Arc<crate::platform_net::SocketTransport>,
	#[cfg(feature = "http-provider")]
	pub(crate) http_provider: Arc<Mutex<Weak<HttpProviderHandle>>>,
}

impl UnauthClient {
	pub fn from_config(client_config: ClientConfig) -> Result<Self, Error> {
		let http = client_config.build_http()?;
		let state = SharedClientState::new(client_config)?;
		Ok(Self {
			reqwest_client: http.reqwest,
			transfer_client: http.transfer,
			#[cfg(platform_net)]
			socket_transport: http.socket_transport,
			state,
			#[cfg(feature = "http-provider")]
			http_provider: Arc::new(Mutex::new(Weak::new())),
		})
	}

	/// The thumbnail policy and decode gate, shared with every [`Client`] descended from this
	/// one.
	pub fn thumbnails(&self) -> &crate::auth::http::ThumbnailConfig {
		self.state.thumbnails()
	}

	pub fn from_stringified(&self, stringified: StringifiedClient) -> Result<Client, Error> {
		let auth_info =
			AuthInfo::from_string_and_version(&stringified.auth_info, stringified.auth_version)?;
		let file_encryption_version = match auth_info {
			AuthInfo::V1(_) | AuthInfo::V2(_) => V2FILE_ENCRYPTION_VERSION,
			AuthInfo::V3(_) => FileEncryptionVersion::V3,
		};
		let meta_encryption_version = match auth_info {
			AuthInfo::V1(_) | AuthInfo::V2(_) => V2META_ENCRYPTION_VERSION,
			AuthInfo::V3(_) => MetaEncryptionVersion::V3,
		};

		let private_key = PrivateKey::from_pkcs8_der(
			&BASE64_STANDARD
				.decode(stringified.private_key)
				.map_err(ConversionError::from)?,
		)
		.map_err(ConversionError::from)?;

		let http_client = Arc::new(AuthClient::from_unauthed(
			self.clone(),
			Arc::new(RwLock::new(APIKey(Cow::Owned(stringified.api_key)))),
		));

		Ok(Client {
			email: stringified.email,
			user_id: stringified.user_id,
			root_dir: RootDirectory::new(
				Uuid::from_str(&stringified.root_uuid).map_err(ConversionError::from)?,
			),
			auth_info: std::sync::RwLock::new(Arc::new(auth_info)),
			file_encryption_version,
			meta_encryption_version,
			public_key: PublicKey::from(&private_key),
			hmac_key: HMACKey::new(&private_key),
			private_key: Arc::new(private_key),
			http_client,
			drive_lock: tokio::sync::RwLock::new(None),
			held_targets: Default::default(),
			notes_lock: tokio::sync::RwLock::new(None),
			chats_lock: tokio::sync::RwLock::new(None),
			auth_lock: tokio::sync::RwLock::new(None),
			open_file_semaphore: tokio::sync::Semaphore::new(crate::consts::MAX_OPEN_FILES),
			#[cfg(any(
				not(all(target_family = "wasm", target_os = "unknown")),
				feature = "wasm-full"
			))]
			socket_handle: std::sync::Mutex::new(WebSocketHandle::default()),
			#[cfg(any(
				not(all(target_family = "wasm", target_os = "unknown")),
				feature = "wasm-full"
			))]
			lock_wait_socket: LockWaitSocket::default(),
			#[cfg(feature = "cache")]
			cache_slot: Default::default(),
			nickname: RwLock::new(None),
			avatar_url: RwLock::new(None),
		})
	}

	pub async fn login(
		&self,
		email: String,
		pwd: &str,
		two_factor_code: &str,
	) -> Result<Client, Error> {
		let info_response = api::v3::auth::info::post(
			self,
			&api::v3::auth::info::Request {
				email: Cow::Borrowed(&email),
			},
		)
		.await?;

		let (client, auth_info, private_key, public_key) = match info_response.auth_version {
			AuthVersion::V1 => {
				v1::login(&email, pwd, two_factor_code, &info_response, self).await?
			}
			AuthVersion::V2 | AuthVersion::V3 => {
				let (client, auth_info, private_key, public_key) = match info_response.auth_version
				{
					AuthVersion::V2 => {
						v2::login(&email, pwd, two_factor_code, &info_response, self).await?
					}
					AuthVersion::V3 => {
						v3::login(&email, pwd, two_factor_code, &info_response, self).await?
					}
					_ => unreachable!(),
				};

				match (public_key, private_key) {
					(Some(public_key), Some(private_key)) => {
						(client, auth_info, private_key, public_key)
					}
					_ => {
						let new_private_key = rsa::PrivateKey::new(&mut rand::rng(), RSA_KEY_SIZE)
							.expect("Failed to generate RSA key pair");

						let new_public_key = new_private_key.to_public_key();
						let encrypted_private_key =
							crypto::rsa::encrypt_private_key(&new_private_key, &auth_info).await?;

						api::v3::user::key_pair::set::post(
							&client,
							&api::v3::user::key_pair::set::Request {
								public_key: RsaDerPublicKey(Cow::Borrowed(&new_public_key)),
								private_key: encrypted_private_key.as_borrowed_cow(),
							},
						)
						.await?;
						(client, auth_info, encrypted_private_key, new_public_key)
					}
				}
			}
		};

		finish_login(
			email,
			info_response.auth_version,
			client,
			auth_info,
			private_key,
			public_key,
		)
		.await
	}

	/// Authenticate with an EXISTING API key in place of the `/v3/login` call — no 2FA code is
	/// ever needed (2FA only guards `/v3/login`; every key this needs is recoverable from the
	/// API key plus the password-derived key). The account must have completed at least one
	/// regular login (so its key pair — and for v3 accounts the DEK — is stored server-side).
	pub async fn login_with_api_key(
		&self,
		email: String,
		pwd: &str,
		api_key: String,
	) -> Result<Client, Error> {
		let info_response = api::v3::auth::info::post(
			self,
			&api::v3::auth::info::Request {
				email: Cow::Borrowed(&email),
			},
		)
		.await?;

		let client = AuthClient::from_unauthed(
			self.clone(),
			Arc::new(std::sync::RwLock::new(filen_types::auth::APIKey(
				Cow::Owned(api_key),
			))),
		);

		let auth_info = match info_response.auth_version {
			AuthVersion::V1 => v1::auth_info_with_api_key(pwd, &client).await?,
			AuthVersion::V2 => v2::auth_info_with_api_key(pwd, &info_response, &client).await?,
			AuthVersion::V3 => v3::auth_info_with_api_key(pwd, &info_response, &client).await?,
		};

		let key_pair = api::v3::user::key_pair::info::get(&client).await?;
		let (Some(public_key), Some(private_key)) = (key_pair.public_key, key_pair.private_key)
		else {
			return Err(Error::custom(
				crate::ErrorKind::Response,
				"account has no stored key pair; complete a regular login once",
			));
		};

		finish_login(
			email,
			info_response.auth_version,
			client,
			auth_info,
			private_key,
			public_key.0.into_owned(),
		)
		.await
	}
}

/// The version-independent tail of every login flow: resolve the key pair, fetch the account's
/// root + user info, and assemble the [`Client`].
async fn finish_login(
	email: String,
	auth_version: AuthVersion,
	client: AuthClient,
	auth_info: crate::auth::AuthInfo,
	private_key: filen_types::crypto::rsa::EncryptedPrivateKey<'static>,
	public_key: rsa::PublicKey,
) -> Result<Client, Error> {
	{
		let (private_key, public_key, hmac) =
			crypto::rsa::get_key_pair(public_key, &private_key, &auth_info).await?;
		let base_folder_uuid = api::v3::user::base_folder::get(&client).await?.uuid;
		let root_dir = RootDirectory::new(base_folder_uuid);

		let (file_encryption_version, meta_encryption_version) = match &auth_version {
			AuthVersion::V1 | AuthVersion::V2 => {
				(V2FILE_ENCRYPTION_VERSION, V2META_ENCRYPTION_VERSION)
			}
			AuthVersion::V3 => (FileEncryptionVersion::V3, MetaEncryptionVersion::V3),
		};

		let user_info = api::v3::user::info::get(&client).await?;

		let http_client = Arc::new(client);

		Ok(Client {
			email,
			user_id: user_info.id,
			root_dir,
			auth_info: std::sync::RwLock::new(Arc::new(auth_info)),
			file_encryption_version,
			meta_encryption_version,
			public_key,
			private_key: Arc::new(private_key),
			hmac_key: hmac,
			http_client: http_client.clone(),
			drive_lock: tokio::sync::RwLock::new(None),
			held_targets: Default::default(),
			notes_lock: tokio::sync::RwLock::new(None),
			chats_lock: tokio::sync::RwLock::new(None),
			auth_lock: tokio::sync::RwLock::new(None),
			open_file_semaphore: tokio::sync::Semaphore::new(crate::consts::MAX_OPEN_FILES),
			#[cfg(any(
				not(all(target_family = "wasm", target_os = "unknown")),
				feature = "wasm-full"
			))]
			socket_handle: std::sync::Mutex::new(WebSocketHandle::default()),
			#[cfg(any(
				not(all(target_family = "wasm", target_os = "unknown")),
				feature = "wasm-full"
			))]
			lock_wait_socket: LockWaitSocket::default(),
			#[cfg(feature = "cache")]
			cache_slot: Default::default(),
			nickname: RwLock::new(None),
			avatar_url: RwLock::new(None),
		})
	}
}

impl UnauthClient {
	pub async fn complete_password_reset(
		&self,
		token: &str,
		email: String,
		new_password: &str,
		recovery_key: Option<&str>,
		two_factor_code: Option<&str>,
	) -> Result<Client, Error> {
		let auth_info_resp = api::v3::auth::info::post(
			self,
			&api::v3::auth::info::Request {
				email: Cow::Borrowed(&email),
			},
		)
		.await?;

		let salt: [u8; 256] = rand::random();
		let salt = hex::encode(salt);
		let (mk, password) =
			crypto::v2::derive_password_and_mk(new_password.as_bytes(), salt.as_bytes())?;

		let mut master_keys = MasterKeys::new_from_key(mk);

		if let Some(recovery_key) = recovery_key {
			let old_keys_vec = master_keys_from_exportable(recovery_key, auth_info_resp.user_id)?;
			master_keys.0.extend(old_keys_vec.into_iter());
		}

		let encrypted = master_keys.to_encrypted().await;

		api::v3::user::password::forgot::reset::post(
			self,
			&api::v3::user::password::forgot::reset::Request {
				token: Cow::Borrowed(token),
				password,
				auth_version: AuthVersion::V2,
				salt: Cow::Borrowed(&salt),
				has_recovery_keys: recovery_key.is_some(),
				new_master_keys: encrypted,
			},
		)
		.await?;

		// I could try and log in here without using a login call
		// but it's annoying with the state management
		// we can do it properly with v4
		// Thread the caller's 2FA code through: for a 2FA-enabled account a hardcoded placeholder
		// would fail the post-reset login even though the reset itself already succeeded.
		self.login(email, new_password, two_factor_code.unwrap_or("XXXXXX"))
			.await
	}

	pub async fn register(
		&self,
		email: String,
		password: &str,
		ref_id: Option<&str>,
		aff_id: Option<&str>,
	) -> Result<(), Error> {
		let (derived_pwd, salt, auth_version) = match NEW_ACCOUNT_AUTH_VERSION {
			AuthVersion::V1 => unreachable!("V1 is not supported for new accounts"),
			AuthVersion::V2 => {
				let salt: [u8; 128] = rand::random();
				let salt = hex::encode(salt);
				let (_mk, pwd) =
					crypto::v2::derive_password_and_mk(password.as_bytes(), salt.as_bytes())?;
				(pwd, salt, AuthVersion::V2)
			}
			AuthVersion::V3 => {
				let salt = SizedHexString::from(rand::random::<[u8; 256]>());
				let (_kek, pwd) = crypto::v3::derive_password_and_kek(password.as_bytes(), &salt)?;
				(pwd, salt.to_string(), AuthVersion::V3)
			}
		};

		api::v3::register::post(
			self,
			&api::v3::register::Request {
				email: Cow::Borrowed(&email),
				salt: Cow::Borrowed(&salt),
				auth_version,
				password: derived_pwd.as_borrowed_cow(),
				ref_id: ref_id.map(Cow::Borrowed),
				aff_id: aff_id.map(Cow::Borrowed),
			},
		)
		.await
	}

	/// Whether the gateway is reachable now: one `v3/health` request through the client's TLS
	/// and proxy settings, with no retry, so a failure is the current state, with its usual
	/// [`ErrorKind`](crate::ErrorKind) (`TlsVerification` for a rejected certificate).
	pub async fn health(&self) -> Result<(), Error> {
		api::v3::health::get_once(self).await
	}

	pub async fn start_password_reset(&self, email: &str) -> Result<(), Error> {
		api::v3::user::password::forgot::post(
			self,
			&api::v3::user::password::forgot::Request {
				email: Cow::Borrowed(email),
			},
		)
		.await
	}

	pub async fn resend_registration_confirmation(&self, email: &str) -> Result<(), Error> {
		api::v3::confirmation::send::post(
			self,
			&api::v3::confirmation::send::Request {
				email: Cow::Borrowed(email),
			},
		)
		.await
	}
}

fn master_keys_from_exportable(recovery_key: &str, user_id: u64) -> Result<Vec<MasterKey>, Error> {
	let regex = regex::Regex::new(
		r"_VALID_FILEN_MASTERKEY_([A-Fa-f0-9]{40,64})@(\d+)_VALID_FILEN_MASTERKEY_",
	)
	.expect("Failed to compile recovery key regex");

	let mut key = Cow::Borrowed(recovery_key);

	let mut caps = regex.captures_iter(&key).peekable();
	if caps.peek().is_none() {
		let decoded = BASE64_STANDARD.decode(recovery_key).map_err(|_| {
			Error::custom(
				crate::ErrorKind::BadRecoveryKey,
				"Failed to decode recovery key from base64",
			)
		})?;
		key = Cow::Owned(String::from_utf8(decoded).map_err(|_| {
			Error::custom(
				crate::ErrorKind::BadRecoveryKey,
				"Failed to decode recovery key from UTF-8",
			)
		})?);
		caps = regex.captures_iter(&key).peekable();
	};

	if caps.peek().is_none() {
		return Err(Error::custom(
			crate::ErrorKind::BadRecoveryKey,
			"Recovery key did not contain any valid master keys",
		));
	}
	caps.map(|cap| {
		let key = cap
			.get(1)
			.expect("Failed to get master key from recovery key (should be impossible)");

		let cap_user_id = cap
			.get(2)
			.expect("Failed to get user ID from recovery key (should be impossible)")
			.as_str()
			.parse::<u64>()
			.map_err(|_| {
				Error::custom(
					crate::ErrorKind::BadRecoveryKey,
					"Failed to parse user ID from recovery key",
				)
			})?;
		if user_id != cap_user_id {
			return Err(Error::custom(
				crate::ErrorKind::BadRecoveryKey,
				"User ID in recovery key does not match the account's user ID",
			));
		}
		MasterKey::from_str(key.as_str()).map_err(|_| {
			Error::custom(
				crate::ErrorKind::BadRecoveryKey,
				"Failed to parse master key from recovery key",
			)
		})
	})
	.collect::<Result<Vec<MasterKey>, Error>>()
}

/// The client a service worker builds from what its page hands it: the page's stringified
/// client, under the page's config, or under the defaults when the page sent none. The config is
/// converted, clamped and checked as for any client, so one the client cannot be built under is
/// refused here.
#[cfg(any(
	all(
		target_family = "wasm",
		target_os = "unknown",
		feature = "service-worker"
	),
	all(test, feature = "uniffi")
))]
pub(crate) fn service_worker_client(
	stringified: StringifiedClient,
	config: Option<crate::auth::http::JsClientConfig>,
) -> Result<Client, Error> {
	UnauthClient::from_config(config.map(ClientConfig::from).unwrap_or_default())?
		.from_stringified(stringified)
}

#[cfg(all(test, feature = "uniffi"))]
mod service_worker_client_tests {
	use rsa::pkcs8::EncodePrivateKey;

	use super::*;
	use crate::{ErrorKind, auth::http::JsClientConfig, consts::FULL_CHUNK_BYTES};

	fn stringified() -> StringifiedClient {
		// tiny key: never used for real crypto, only to make a client that parses
		let key = PrivateKey::new(&mut rand::rng(), 1024).expect("a test key");
		StringifiedClient {
			email: "worker@example.com".to_owned(),
			user_id: 1,
			root_uuid: Uuid::from_u128(1).to_string(),
			auth_info: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
				.to_owned(),
			private_key: BASE64_STANDARD
				.encode(key.to_pkcs8_der().expect("a test key encodes").as_bytes()),
			api_key: "test-api-key".to_owned(),
			auth_version: 2,
			max_parallel_requests: None,
			max_io_memory_usage: None,
		}
	}

	fn config() -> JsClientConfig {
		JsClientConfig {
			concurrency: None,
			rate_limit_per_sec: None,
			upload_bandwidth_kilobytes_per_sec: None,
			download_bandwidth_kilobytes_per_sec: None,
			log_level: None,
			file_io_memory_budget: None,
			thumbnail_mem_budget: None,
			thumbnail_max_source_bytes: None,
			thumbnail_decode_concurrency: None,
			#[cfg(feature = "archive")]
			archive_codec_mem_budget: None,
			#[cfg(feature = "archive")]
			archive_job_concurrency: None,
			#[cfg(feature = "archive")]
			archive_retained_budget: None,
			batch_window_ms: None,
			max_concurrent_files: None,
		}
	}

	/// The worker client's request concurrency and file-io budget.
	fn limits(client: &Client) -> (usize, usize) {
		let state = client.unauthed().state();
		(state.max_concurrency(), state.memory_budget())
	}

	#[test]
	fn without_a_config_the_worker_client_has_the_defaults() {
		let defaults = SharedClientState::new(ClientConfig::default()).expect("valid defaults");
		let client = service_worker_client(stringified(), None).expect("the client parses");
		assert_eq!(
			limits(&client),
			(defaults.max_concurrency(), defaults.memory_budget())
		);
		assert_eq!(client.email(), "worker@example.com");
	}

	#[test]
	fn the_pages_config_reaches_the_worker_client() {
		let client = service_worker_client(
			stringified(),
			Some(JsClientConfig {
				concurrency: Some(8),
				file_io_memory_budget: Some(
					u64::try_from(4 * FULL_CHUNK_BYTES).expect("fits a u64"),
				),
				..config()
			}),
		)
		.expect("the client parses");
		assert_eq!(limits(&client), (8, 4 * FULL_CHUNK_BYTES));
	}

	#[test]
	fn a_config_is_clamped_as_for_any_client() {
		let client = service_worker_client(
			stringified(),
			Some(JsClientConfig {
				concurrency: Some(0),
				file_io_memory_budget: Some(u64::MAX),
				..config()
			}),
		)
		.expect("both ends are clamped, not refused");
		assert_eq!(limits(&client), (1, tokio::sync::Semaphore::MAX_PERMITS));
	}

	/// A budget that holds no chunk would hang every download in the worker; it is refused
	/// with an error instead, before the client exists.
	#[test]
	fn a_config_whose_budget_holds_no_chunk_is_refused() {
		let refused = service_worker_client(
			stringified(),
			Some(JsClientConfig {
				file_io_memory_budget: Some(
					u64::try_from(FULL_CHUNK_BYTES - 1).expect("fits a u64"),
				),
				..config()
			}),
		)
		.expect_err("a budget under one chunk is refused");
		assert_eq!(refused.kind(), ErrorKind::InvalidState);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn auth_info_convert_into_exportable() {
		let auth_info = AuthInfo::V2(v2::AuthInfo {
			master_keys: MasterKeys(vec![
				MasterKey::from_str(
					"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
				)
				.unwrap(),
				MasterKey::from_str(
					"fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
				)
				.unwrap(),
			]),
		});
		let exported = auth_info.convert_into_exportable(123456).unwrap();
		assert_eq!(
			exported,
			"X1ZBTElEX0ZJTEVOX01BU1RFUktFWV8wMTIzNDU2Nzg5YWJjZGVmMDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3ODlhYmNkZWYwMTIzNDU2Nzg5YWJjZGVmQDEyMzQ1Nl9WQUxJRF9GSUxFTl9NQVNURVJLRVlffF9WQUxJRF9GSUxFTl9NQVNURVJLRVlfZmVkY2JhOTg3NjU0MzIxMGZlZGNiYTk4NzY1NDMyMTBmZWRjYmE5ODc2NTQzMjEwZmVkY2JhOTg3NjU0MzIxMEAxMjM0NTZfVkFMSURfRklMRU5fTUFTVEVSS0VZXw=="
		);
		let expected_master_keys = match auth_info {
			AuthInfo::V2(info) => info.master_keys.0,
			_ => unreachable!(),
		};
		let master_keys_vec = master_keys_from_exportable(&exported, 123456).unwrap();
		assert_eq!(master_keys_vec, expected_master_keys);
	}

	#[test]
	fn auth_info_convert_into_exportable_non_base64() {
		let keys = vec![
			MasterKey::from_str("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
				.unwrap(),
			MasterKey::from_str("fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210")
				.unwrap(),
		];
		let not_base_64_exported =
			crate::auth::make_master_key_string_from_keys(123456, &keys).unwrap();
		assert_eq!(
			not_base_64_exported,
			"_VALID_FILEN_MASTERKEY_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef@123456_VALID_FILEN_MASTERKEY_|_VALID_FILEN_MASTERKEY_fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210@123456_VALID_FILEN_MASTERKEY_"
		);
		let master_keys_vec = master_keys_from_exportable(&not_base_64_exported, 123456).unwrap();
		assert_eq!(master_keys_vec, keys);
	}

	#[test]
	fn master_keys_from_exportable_accepts_v1_and_v2_keys() {
		// v1 master keys are 40 hex chars (sha1-based); v2 keys are 64 hex chars.
		// convert_into_exportable emits both widths, and upgraded accounts export a
		// chain containing both, so import must accept 40-hex keys or the v1 key is
		// silently dropped (losing access to v1-encrypted items).
		let keys = vec![
			MasterKey::from_str("0123456789abcdef0123456789abcdef01234567").unwrap(),
			MasterKey::from_str("fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210")
				.unwrap(),
		];
		let exported = crate::auth::make_master_key_string_from_keys(123456, &keys).unwrap();
		let master_keys_vec = master_keys_from_exportable(&exported, 123456).unwrap();
		assert_eq!(master_keys_vec, keys);
	}

	/// A proxy that counts the requests reaching it and answers each `answer`.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	async fn counting_proxy(
		answer: &'static [u8],
	) -> (
		std::net::SocketAddr,
		std::sync::Arc<std::sync::atomic::AtomicUsize>,
	) {
		use tokio::io::AsyncWriteExt;

		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
		let counted = std::sync::Arc::clone(&requests);
		tokio::spawn(async move {
			while let Ok((mut socket, _)) = listener.accept().await {
				let counted = std::sync::Arc::clone(&counted);
				tokio::spawn(async move {
					let head = crate::auth::http::test_support::read_head(&mut socket).await;
					assert!(head.starts_with("CONNECT gateway.filen.io:443"), "{head}");
					counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
					socket.write_all(answer).await.ok();
				});
			}
		});
		(addr, requests)
	}

	/// A health check is one request: a gateway that cannot be reached fails it at once, with the
	/// request's own error, where every other request would be retried.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn the_health_check_is_one_request_without_retries() {
		for answer in [
			&b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n"[..],
			b"",
		] {
			let (proxy, requests) = counting_proxy(answer).await;
			let client = crate::auth::http::test_support::unauthed_via_proxy(
				ClientConfig::default(),
				&format!("http://{proxy}"),
			);
			let error = client.health().await.unwrap_err();
			assert_eq!(error.kind(), crate::ErrorKind::Reqwest, "{error}");
			assert_eq!(
				requests.load(std::sync::atomic::Ordering::SeqCst),
				1,
				"{error}"
			);
		}
	}

	/// The sync engine's probe of the same endpoint is retried as any other request, so it rides
	/// out a short connect failure; only `health` is a single attempt.
	#[cfg(all(
		feature = "sync-engine",
		not(all(target_family = "wasm", target_os = "unknown"))
	))]
	#[tokio::test]
	async fn the_sync_engines_health_probe_is_retried() {
		let (proxy, requests) =
			counting_proxy(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
		let client = crate::auth::http::test_support::unauthed_via_proxy(
			ClientConfig::default(),
			&format!("http://{proxy}"),
		);
		let error = api::v3::health::get_retried(&client).await.unwrap_err();
		assert_eq!(error.kind(), crate::ErrorKind::Reqwest, "{error}");
		assert!(
			requests.load(std::sync::atomic::Ordering::SeqCst) > 1,
			"{error}"
		);
	}

	/// An unreachable gateway reads as such through a logged-in client too.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[tokio::test]
	async fn a_logged_in_client_checks_the_gateways_health_the_same_way() {
		let error = test_support::offline_client().health().await.unwrap_err();
		assert_eq!(error.kind(), crate::ErrorKind::Reqwest, "{error}");
		assert!(
			error.to_string().contains(api::v3::health::ENDPOINT),
			"{error}"
		);
	}
}

#[cfg(all(test, not(all(target_family = "wasm", target_os = "unknown"))))]
pub(crate) mod test_support {
	use rsa::pkcs8::EncodePrivateKey;

	use super::*;
	use crate::auth::http::test_support::unauthed_via_proxy;

	/// A client whose every request fails without leaving the machine: each one goes to a local
	/// proxy that hangs up.
	pub(crate) fn offline_unauthed() -> UnauthClient {
		offline_unauthed_with(ClientConfig::default())
	}

	/// An [`offline_unauthed`] client built from `config`.
	pub(crate) fn offline_unauthed_with(config: ClientConfig) -> UnauthClient {
		unauthed_via_proxy(config, hanging_up_proxy())
	}

	/// The URL of a local proxy that ends every connection as it is made. A port nothing listens on
	/// would do as well, but Windows tries a refused connection again for two seconds.
	fn hanging_up_proxy() -> &'static str {
		static PROXY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
		PROXY.get_or_init(|| {
			let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
			let proxy = format!("http://{}", listener.local_addr().unwrap());
			std::thread::spawn(move || listener.incoming().for_each(drop));
			proxy
		})
	}

	/// A logged-in [`offline_unauthed`] client. The error a call fails with names the URL of the
	/// request that failed, so a test can tell which request the call sent first.
	///
	/// A chunk of a transfer fails as any other request: its budget's waits would pass on the
	/// paused clock while the refused connection takes real time, so how far it got would vary.
	pub(crate) fn offline_client() -> Client {
		logged_in(crate::auth::http::test_support::without_transfer_waits(
			offline_unauthed(),
		))
	}

	/// A logged-in client built from `config` whose every request goes through the HTTP proxy at
	/// `proxy`: an `https` request arrives there as `CONNECT <host>:443`, and whatever the proxy
	/// answers it with is what the request fails with.
	///
	/// A chunk of a transfer is sent again as any other request: the scripted proxy answers in
	/// real time while a transfer's waits pass at once on the paused clock.
	pub(crate) fn client_via_proxy(config: ClientConfig, proxy: std::net::SocketAddr) -> Client {
		logged_in(crate::auth::http::test_support::without_transfer_waits(
			unauthed_via_proxy(config, &format!("http://{proxy}")),
		))
	}

	/// `unauthed`, logged in to an account that does not exist.
	pub(crate) fn logged_in(unauthed: UnauthClient) -> Client {
		// tiny key: never used for real crypto, only to make a client that parses
		let key = PrivateKey::new(&mut rand::rng(), 1024).expect("a test key");
		let client = unauthed
			.from_stringified(StringifiedClient {
				email: "offline@example.com".to_owned(),
				user_id: 1,
				root_uuid: Uuid::from_u128(1).to_string(),
				auth_info: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
					.to_owned(),
				private_key: BASE64_STANDARD
					.encode(key.to_pkcs8_der().expect("a test key encodes").as_bytes()),
				api_key: "test-api-key".to_owned(),
				auth_version: 2,
				max_parallel_requests: None,
				max_io_memory_usage: None,
			})
			.expect("the client parses");
		crate::auth::test_support::without_lock_wait_socket(client)
	}

	/// Whether `error` is the failure of a lock request (`v3/user/lock`): what a call that takes
	/// a lock before anything else fails with on an [`offline_client`].
	pub(crate) fn is_lock_request_failure(error: &Error) -> bool {
		error.to_string().contains(api::v3::user::lock::ENDPOINT)
	}
}
