use std::rc::Rc;

use crate::{
	Error, ErrorKind,
	auth::{Client, StringifiedClient, http::JsClientConfig, unauth::service_worker_client},
	fs::file::{enums::RemoteFileType, traits::HasFileInfo},
	io::client_impl::IoSharedClientExt,
	network::{TransferNet, TransferNetListener, TransferNetState, call_js_listener},
};

use super::shared::*;

#[derive(Clone)]
#[wasm_bindgen::prelude::wasm_bindgen(js_name = "Client")]
pub struct ServiceWorkerClient {
	client: Rc<Client>,
}

impl ServiceWorkerClient {
	pub(crate) fn inner(&self) -> &Client {
		&self.client
	}

	pub(crate) fn new(client: Client) -> Self {
		Self {
			client: Rc::new(client),
		}
	}
}

#[filen_macros::js_exports]
#[wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")]
impl ServiceWorkerClient {
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "downloadFileToWriter")]
	pub async fn download_file_to_writer(
		&self,
		params: DownloadFileStreamParams,
	) -> Result<(), Error> {
		// we handle the progress callback here because it's easier to not have to spawn another local task
		// to pass through the progress updates
		let progress_callback = params.progress.map(|progress| {
			move |bytes: u64| {
				let _ = progress.call1(&wasm_bindgen::JsValue::UNDEFINED, &bytes.into());
			}
		});

		let (mut writer, result_receiver) = stream_writer(
			params.writer,
			progress_callback,
			"got error when converting to WritableStream",
		)?;

		let this = self.inner();
		// Called on this thread, where the download runs.
		let net = TransferNet::new(params.on_network_state.map(|listener| {
			Rc::new(move |state: TransferNetState| call_js_listener(&listener, &state))
				as TransferNetListener
		}));

		params
			.managed_future
			.into_js_managed_future(async move {
				let file = RemoteFileType::try_from(params.file)?;
				net.scope(this.download_file_to_writer_for_range(
					&file,
					&mut writer,
					None,
					params.start.unwrap_or(0),
					params.end.unwrap_or(file.size()),
				))
				.await?;
				result_receiver.await.unwrap_or_else(|_| {
					Err(Error::custom(
						ErrorKind::Cancelled,
						"download task cancelled",
					))
				})
			})?
			.await
	}
}

// #[wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")]
// impl ServiceWorkerClient {
// 	#[cfg_attr(
// 		all(target_family = "wasm", target_os = "unknown"),
// 		wasm_bindgen::prelude::wasm_bindgen(js_name = "downloadItemsToZip")
// 	)]
// 	pub async fn download_items_to_zip(
// 		&self,
// 		params: DownloadFileToZipParams,
// 	) -> Result<(), Error> {
// 		let (data_sender, data_receiver) = tokio::sync::mpsc::channel::<Vec<u8>>(10);
// 		let writer = wasm_streams::WritableStream::from_raw(params.writer)
// 			.try_into_async_write()
// 			.map_err(|(e, _)| {
// 				Error::custom(
// 					ErrorKind::Conversion,
// 					format!("failed to convert WritableStream to AsyncWrite: {:?}", e),
// 				)
// 			})?;

// 		let (result_sender, result_receiver) = tokio::sync::oneshot::channel::<Result<(), Error>>();

// 		spawn_buffered_write_future(data_receiver, writer, None::<fn(u64)>, result_sender);

// 		let items = params
// 			.items
// 			.into_iter()
// 			.map(TryInto::try_into)
// 			.collect::<Result<Vec<_>, ConversionError>>()
// 			.map_err(Error::from)?;

// 		let progress_callback = params.progress.into_rust_callback();

// 		let this = self.inner();

// 		params
// 			.managed_future
// 			.into_js_managed_future(async move {
// 				let writer = StreamWriter::new(data_sender);

// 				this.download_items_to_zip(&items, writer, progress_callback.as_ref())
// 					.await?;
// 				result_receiver.await.unwrap_or_else(|e| {
// 					Err(Error::custom(
// 						ErrorKind::IO,
// 						format!("zip download result_sender dropped: {}", e),
// 					))
// 				})
// 			})?
// 			.await
// 	}
// }

/// The client a page handed over with `toStringified`, under `config`: the page's own, so the
/// worker's downloads keep to the same limits, or the defaults when left out. Of its settings
/// `concurrency`, `rateLimitPerSec` and `fileIoMemoryBudget` apply here, clamped and checked as
/// `UnauthClient.from_config` does them, and the rest are ignored: this build makes no
/// thumbnails and installs no logger, and no wasm build limits bandwidth.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = "fromStringified")]
pub fn from_stringified(
	serialized: StringifiedClient,
	config: Option<JsClientConfig>,
) -> Result<ServiceWorkerClient, Error> {
	Ok(ServiceWorkerClient::new(service_worker_client(
		serialized, config,
	)?))
}
