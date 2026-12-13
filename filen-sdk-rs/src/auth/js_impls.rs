use std::{num::NonZeroU32, sync::Arc};

use filen_macros::js_type;
use filen_types::auth::FilenSDKConfig;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen::prelude::*;

use crate::{
	Error,
	auth::{
		Client, StringifiedClient, TwoFASecret,
		http::{ClientConfig, JsClientConfig},
		unauth::UnauthClient,
	},
	runtime::do_on_commander,
};

#[derive(Clone)]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen(js_name = "Client")
)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Object))]
pub struct JsClient {
	client: Arc<Client>,
}

impl JsClient {
	pub(crate) fn new(client: Client) -> Self {
		Self {
			client: Arc::new(client),
		}
	}

	pub(crate) fn inner(&self) -> Arc<Client> {
		self.client.clone()
	}

	pub(crate) fn inner_ref(&self) -> &Client {
		&self.client
	}
}

#[js_type(import)]
pub struct ChangePasswordParams {
	pub current_password: String,
	pub new_password: String,
}

#[cfg(feature = "uniffi")]
#[uniffi::export]
pub fn init() {
	// Idempotent: installs the per-target tracing subscriber (logcat on Android, os_log on
	// iOS) unless a host already installed one. Safe to call alongside the cache's init.
	crate::obs::try_init(crate::auth::http::LogLevel::Info);
}

/// Set the SDK's global log level at runtime (e.g. a "verbose logging" toggle on a device).
/// No-op until the subscriber has been installed via [`init`] or the cache's init.
#[cfg_attr(feature = "uniffi", uniffi::export)]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_name = "setLogLevel")
)]
pub fn set_log_level(level: crate::auth::http::LogLevel) {
	crate::obs::set_log_level(level);
}

#[filen_macros::js_exports]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen(js_class = "Client")
)]
#[cfg_attr(feature = "uniffi", uniffi::export)]
impl JsClient {
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "toStringified")
	)]
	#[napi_export]
	pub async fn to_stringified(&self) -> StringifiedClient {
		let this = self.inner();
		crate::runtime::do_on_commander(
			move || async move { Ok::<_, Error>(this.to_stringified()) },
		)
		.await
		// Only a commander worker that never started fails a call, and with it gone nothing
		// else can be holding the client's locks, so reading the client here cannot block.
		.unwrap_or_else(|_| self.inner_ref().to_stringified())
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "deleteAccount")
	)]
	pub async fn delete_account(&self, two_factor_code: Option<String>) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			this.delete_account(two_factor_code.as_deref().unwrap_or("XXXXXX"))
				.await
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "changePassword")
	)]
	pub async fn change_password(&self, params: ChangePasswordParams) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			this.change_password(&params.current_password, &params.new_password)
				.await
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "exportMasterKeys")
	)]
	pub async fn export_master_keys(&self) -> Result<String, Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.export_master_keys().await }).await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "generate2FASecret")
	)]
	pub async fn generate_2fa_secret(&self) -> Result<TwoFASecret, Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.generate_2fa_secret().await }).await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "enable2FAGetRecoveryKey")
	)]
	pub async fn enable_2fa_get_recovery_key(
		&self,
		two_factor_code: String,
	) -> Result<String, Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.enable_2fa(&two_factor_code).await }).await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "disable2FA")
	)]
	pub async fn disable_2fa(&self, two_factor_code: String) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.disable_2fa(&two_factor_code).await }).await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "setRequestRateLimit")
	)]
	#[napi_export]
	pub async fn set_request_rate_limit(&self, requests_per_sec: u32) -> Result<(), Error> {
		let this = self.inner();

		let requests_per_sec = NonZeroU32::new(requests_per_sec).ok_or_else(|| {
			Error::custom(
				crate::ErrorKind::InvalidState,
				"requests per second rate limit needs to be > 0",
			)
		})?;
		do_on_commander(move || async move {
			this.set_request_rate_limit(requests_per_sec).await;
			Ok(())
		})
		.await
	}

	/// How many file chunks upload or download at once from now on, at least 1 (0 counts as 1),
	/// as `concurrency` in the client's config; other requests keep their 4 places more. Nothing
	/// in flight is cancelled: lowered below the chunks in flight, it lets them finish and starts
	/// no new one until fewer than the new limit run. A transfer already running keeps the width
	/// it fans out to, while its chunks go through the new limit. Clients sharing this client's
	/// state (from one unauthed client) change with it.
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "setConcurrency")
	)]
	#[napi_export]
	pub async fn set_concurrency(&self, concurrency: u32) -> Result<(), Error> {
		let concurrency = usize::try_from(concurrency).unwrap_or(usize::MAX);
		let this = self.inner();
		do_on_commander(move || async move {
			this.set_concurrency(concurrency);
			Ok(())
		})
		.await
	}

	/// The file-IO memory budget from now on, in bytes, as `fileIoMemoryBudget` in the client's
	/// config: rejected with `InvalidState` where construction rejects it (below one chunk; with
	/// the HTTP provider, below two), leaving the budget as it was. Nothing in flight gives up
	/// memory it holds: lowered below what is held, it hands out no more until less than the new
	/// budget is held. Streams size their read-ahead against the budget in effect when they start.
	/// Clients sharing this client's state (from one unauthed client) change with it.
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "setFileIoMemoryBudget")
	)]
	#[napi_export]
	pub async fn set_file_io_memory_budget(&self, budget: u64) -> Result<(), Error> {
		// clamped to the semaphore's ceiling by the setter, as a config's budget is
		let budget = usize::try_from(budget).unwrap_or(usize::MAX);
		let this = self.inner();
		do_on_commander(move || async move { this.set_file_io_memory_budget(budget) }).await
	}

	/// How many files upload or download at once from now on, 0 for no limit, as
	/// `maxConcurrentFiles` in the client's config. Nothing in flight is stopped: raised, the files
	/// waiting start at once; lowered, the files moving finish and none starts until fewer than
	/// the new limit move. Clients sharing this client's state (from one unauthed client) change
	/// with it.
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "setMaxConcurrentFiles")
	)]
	#[napi_export]
	pub async fn set_max_concurrent_files(&self, max: u32) -> Result<(), Error> {
		let max = crate::auth::http::max_concurrent_files(max);
		let this = self.inner();
		do_on_commander(move || async move {
			this.set_max_concurrent_files(max);
			Ok(())
		})
		.await
	}

	/// The bandwidth limits from now on, in kilobytes per second, 0 for none. Upload limits below
	/// 16 KB/s are clamped up to 16 KB/s, the upload chunking granularity. Note the asymmetry with
	/// construction: `upload_bandwidth_kilobytes_per_sec` values in 1..16 are rejected as an error
	/// there, while this runtime setter silently clamps them.
	#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
	#[napi_export]
	pub async fn set_bandwidth_limits(&self, upload_kbps: u32, download_kbps: u32) {
		let upload_kbps = NonZeroU32::new(upload_kbps);
		let download_kbps = NonZeroU32::new(download_kbps);

		let this = self.inner();
		// Only a commander worker that never started fails this, and then no transfer runs to limit.
		let _ = do_on_commander(move || async move {
			this.set_bandwidth_limits(upload_kbps, download_kbps).await;
			Ok::<_, Error>(())
		})
		.await;
	}

	/// Whether the gateway is reachable now: one request, no retry. Rejects with the request's
	/// error (`TlsVerification` for a rejected certificate).
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), wasm_bindgen)]
	#[napi_export]
	pub async fn health(&self) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.health().await }).await
	}

	/// Asks the socket to reconnect now if it is waiting out a backoff pause after failed
	/// attempts, with the backoff reset: call it when the network changes or the app comes to
	/// the foreground. Does nothing while the socket is connected or connecting, or before any
	/// listener opened it, and a burst of calls costs at most one connection attempt.
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "reconnectSocket")
	)]
	#[napi_export]
	pub async fn reconnect_socket(&self) {
		let this = self.inner();
		// Only a commander worker that never started fails this, and then no socket task exists.
		let _ = do_on_commander(move || async move {
			this.reconnect_socket();
			Ok::<_, Error>(())
		})
		.await;
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "getUnauthed")
	)]
	pub fn get_unauthed(&self) -> UnauthJsClient {
		UnauthJsClient::new(self.inner_ref().get_unauthed())
	}

	/// Takes the client's "auth" lock while it runs.
	/// Do not call it while holding an "auth" lock taken with `acquireLock`: that
	/// lock bypasses the client's lock sharing, so this call waits until it is released.
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "changeEmail")
	)]
	pub async fn change_email(&self, password: String, new_email: String) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.change_email(&password, &new_email).await }).await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "toSDKConfig")
	)]
	pub fn to_sdk_config(&self) -> FilenSDKConfig {
		self.inner_ref().to_sdk_config()
	}
}

#[js_type(import)]
pub struct CompletePasswordResetParams {
	pub token: String,
	pub email: String,
	pub new_password: String,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(default)
	)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub recover_key: Option<String>,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(default)
	)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub two_factor_code: Option<String>,
}

#[js_type(import)]
pub struct RegisterParams {
	pub email: String,
	pub password: String,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(default)
	)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub ref_id: Option<String>,
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		tsify(type = "string"),
		serde(default)
	)]
	#[cfg_attr(feature = "uniffi", uniffi(default = None))]
	pub aff_id: Option<String>,
}

#[derive(Clone)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Object))]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_name = "UnauthClient")
)]
pub struct UnauthJsClient {
	inner: Arc<UnauthClient>,
}

impl UnauthJsClient {
	pub(crate) fn new(unauth: UnauthClient) -> Self {
		Self {
			inner: Arc::new(unauth),
		}
	}

	pub(crate) fn inner(&self) -> Arc<UnauthClient> {
		Arc::clone(&self.inner)
	}

	pub(crate) fn inner_ref(&self) -> &UnauthClient {
		&self.inner
	}
}

#[cfg_attr(feature = "uniffi", uniffi::export)]
#[cfg(any(feature = "uniffi", all(target_family = "wasm", target_os = "unknown")))]
impl UnauthClient {}

#[filen_macros::js_exports]
#[cfg(any(
	all(target_family = "wasm", target_os = "unknown"),
	feature = "uniffi",
	feature = "napi"
))]
#[cfg_attr(feature = "uniffi", uniffi::export)]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_class = "UnauthClient")
)]
impl UnauthJsClient {
	#[napi_export]
	#[cfg_attr(feature = "uniffi", uniffi::constructor)]
	pub fn from_config(client_config: JsClientConfig) -> Result<Self, Error> {
		let config: ClientConfig = client_config.into();
		Ok(Self::new(UnauthClient::from_config(config)?))
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "fromStringified")
	)]
	#[napi_export]
	pub fn from_stringified(
		&self,
		serialized: StringifiedClient,
	) -> Result<super::JsClient, Error> {
		Ok(super::JsClient::new(
			self.inner_ref().from_stringified(serialized)?,
		))
	}

	/// Whether the gateway is reachable now: one request, no retry. Rejects with the request's
	/// error (`TlsVerification` for a rejected certificate).
	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), wasm_bindgen)]
	#[napi_export]
	pub async fn health(&self) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.health().await }).await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "startPasswordReset")
	)]
	pub async fn start_password_reset(&self, email: String) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.start_password_reset(&email).await }).await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "completePasswordReset")
	)]
	pub async fn complete_password_reset(
		&self,
		params: CompletePasswordResetParams,
	) -> Result<JsClient, Error> {
		let this = self.inner();
		let client = do_on_commander(move || async move {
			this.complete_password_reset(
				&params.token,
				params.email,
				&params.new_password,
				params.recover_key.as_deref(),
				params.two_factor_code.as_deref(),
			)
			.await
		})
		.await?;
		Ok(JsClient::new(client))
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "register")
	)]
	pub async fn register(&self, params: RegisterParams) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			this.register(
				params.email,
				&params.password,
				params.ref_id.as_deref(),
				params.aff_id.as_deref(),
			)
			.await
		})
		.await
	}

	#[cfg_attr(all(target_family = "wasm", target_os = "unknown"), wasm_bindgen)]
	#[napi_export]
	pub async fn login(&self, params: crate::js::LoginParams) -> Result<JsClient, Error> {
		let this = self.inner();
		let client = do_on_commander(move || async move {
			this.login(
				params.email,
				&params.password,
				params.two_factor_code.as_deref().unwrap_or("XXXXXX"),
			)
			.await
		})
		.await?;
		Ok(JsClient::new(client))
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen(js_name = "resendRegistrationConfirmation")
	)]
	pub async fn resend_registration_confirmation(&self, email: String) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.resend_registration_confirmation(&email).await })
			.await
	}
}

// The web's own, as its exported async calls that take arguments settle with a `Result`; the
// bindings above keep their shipped signature.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[filen_macros::js_exports]
#[wasm_bindgen(js_class = "Client")]
impl JsClient {
	/// The bandwidth limits from now on, in kilobytes per second, 0 for none. A chunk goes out, or
	/// comes in, whole, at the link's speed, and the next waits its turn: the limits hold on
	/// average over chunks.
	#[wasm_bindgen(js_name = "setBandwidthLimits")]
	pub async fn set_bandwidth_limits(
		&self,
		upload_kbps: u32,
		download_kbps: u32,
	) -> Result<(), Error> {
		let upload_kbps = NonZeroU32::new(upload_kbps);
		let download_kbps = NonZeroU32::new(download_kbps);

		let this = self.inner();
		do_on_commander(move || async move {
			this.set_bandwidth_limits(upload_kbps, download_kbps).await;
			Ok(())
		})
		.await
	}
}
