use filen_types::fs::{StableUuid, UuidStr};

use crate::{Error, auth::JsClient, error::ResultExt, js::File, runtime::do_on_commander};

#[filen_macros::js_exports]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")
)]
#[cfg_attr(feature = "uniffi", uniffi::export)]
impl JsClient {
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getFile")
	)]
	pub async fn get_file(&self, uuid: UuidStr) -> Result<File, Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.get_file(uuid.into()).await.map(File::from) })
			.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getFileOptional")
	)]
	#[napi_export]
	pub async fn get_file_optional(&self, uuid: UuidStr) -> Result<Option<File>, Error> {
		self.get_file(uuid).await.optional()
	}

	/// The current head of a file's lineage, which carries a new `uuid` after every content
	/// edit. `undefined` only when the server does not know the lineage (permanently deleted);
	/// a trashed head still resolves, with a `trash` parent.
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "getFileByStableUuidOptional")
	)]
	#[napi_export]
	pub async fn get_file_by_stable_uuid_optional(
		&self,
		stable_uuid: StableUuid,
	) -> Result<Option<File>, Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			this.get_file_by_stable_uuid(stable_uuid)
				.await
				.map(File::from)
				.optional()
		})
		.await
	}
}
