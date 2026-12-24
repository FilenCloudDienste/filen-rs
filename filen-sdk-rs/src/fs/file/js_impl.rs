use std::sync::Arc;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use std::rc::Rc;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use crate::{
	ErrorKind,
	fs::file::traits::HasFileInfo,
	js::{network_dispatch, network_transfer, spawn_local_dispatch, stream_pump::stream_pump},
	util::MaybeSendCallback,
};

use crate::{
	Error,
	auth::{JsClient, js_impls::UnauthJsClient, shared_client::SharedClient},
	fs::{
		categories::{DirType, Normal},
		file::enums::RemoteFileType,
	},
	io::client_impl::IoSharedClientExt,
	js::{
		AnyFile, AnyNormalDir, File, FileMetaChanges, FileVersion, ManagedFuture, UploadFileParams,
	},
	network::TransferNet,
	runtime::do_on_commander,
	schedule::Lane,
};

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use bytes::Bytes;
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
use futures::AsyncRead;
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen::prelude::JsValue;

/// The bytes of a JS `ReadableStream`, which a task on the calling thread reads because the stream
/// cannot be moved to the commander, and the commander puts into `receiver` (`StreamPump::start`).
/// A read error arrives in-band as the last item and is returned as one, so the upload fails rather
/// than taking the closed channel for the end of the stream and finishing a truncated file.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
struct StreamReader {
	receiver: tokio::sync::mpsc::Receiver<Result<Vec<u8>, Error>>,
	/// What `buf` had no room for of the last chunk received, handed out before the next one.
	leftover: Bytes,
}

#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
impl AsyncRead for StreamReader {
	fn poll_read(
		mut self: std::pin::Pin<&mut Self>,
		cx: &mut std::task::Context<'_>,
		buf: &mut [u8],
	) -> std::task::Poll<std::io::Result<usize>> {
		while self.leftover.is_empty() {
			match std::task::ready!(self.receiver.poll_recv(cx)) {
				Some(Ok(chunk)) => self.leftover = Bytes::from(chunk),
				Some(Err(e)) => return std::task::Poll::Ready(Err(std::io::Error::other(e))),
				// the pump ends the channel only at the end of the stream
				None => return std::task::Poll::Ready(Ok(0)),
			}
		}
		let len = std::cmp::min(buf.len(), self.leftover.len());
		buf[..len].copy_from_slice(&self.leftover.split_to(len));
		std::task::Poll::Ready(Ok(len))
	}
}

/// Turns the byte deltas an upload reports (the bytes uploaded since its last report) into the
/// running total handed to `report`, which is what a JS `progress` callback gets.
#[cfg(any(all(target_family = "wasm", target_os = "unknown"), test))]
fn running_total(report: impl Fn(u64)) -> impl FnMut(u64) {
	let mut total = 0u64;
	move |delta| {
		total = total.saturating_add(delta);
		report(total);
	}
}

#[filen_macros::js_exports]
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")]
impl JsClient {
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "uploadFile")]
	pub async fn upload_file(
		&self,
		data: Vec<u8>,
		params: UploadFileParams,
	) -> Result<File, JsValue> {
		let this = self.inner();

		let file = params
			.managed_future
			.into_js_managed_commander_future(move || async move {
				let builder = params.file_builder_params.into_file_builder(&this)?;
				this.upload_file(builder, &data).await
			})?
			.await?;

		Ok(file.into())
	}

	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "uploadFileFromReader")]
	pub async fn upload_file_from_reader(
		&self,
		params: crate::js::UploadFileStreamParams,
	) -> Result<File, JsValue> {
		let (pump, broken) = stream_pump(params.reader, params.known_size)?;

		// `progress` gets the bytes uploaded so far, as the writer counts them once each chunk is
		// uploaded, not once it is read from the stream: the reads run ahead of the uploads by as
		// much as the file IO budget. The writer reports on the commander, where the JS function
		// cannot go, so the reports cross to this thread.
		let (progress_sender, progress_delivered) = params
			.progress
			.map(|progress| {
				spawn_local_dispatch(running_total(move |uploaded: u64| {
					let _ = progress.call1(&JsValue::UNDEFINED, &uploaded.into());
				}))
			})
			.unzip();
		let (network_sender, network_delivered) = network_dispatch(params.on_network_state);

		let this = self.inner();

		let managed_future = params.managed_future;
		let upload = managed_future.into_js_managed_commander_future(move || async move {
			let builder = params.file_builder_params.into_file_builder(&this)?;
			let progress = progress_sender.map(|sender| -> MaybeSendCallback<'static, u64> {
				Rc::new(move |uploaded| {
					// the dispatch ends only once every sender is gone
					let _ = sender.send(uploaded);
				})
			});
			let open = || StreamReader {
				receiver: pump.start(),
				leftover: Bytes::new(),
			};
			network_transfer(network_sender)
				.scope(this.upload_file_in_turn(builder, open, progress, params.known_size))
				.await
		})?;
		let file = tokio::select! {
			biased;
			file = upload => file,
			// A stream that breaks while the file waits for its turn fails the upload at once, which
			// is dropped, ending it on the commander.
			error = broken => Err(error),
		};

		// The upload has ended and dropped its senders. Its network states, the last that it
		// ended, are delivered before the call settles, whatever its outcome; an abort that drops
		// the upload ends it as well. Its progress reports are waited for once it succeeded: the
		// last one, the file's size, before the call resolves.
		if let Some(delivered) = network_delivered {
			let _ = delivered.await;
		}
		let file = file?;
		if let Some(delivered) = progress_delivered {
			let _ = delivered.await;
		}

		Ok(file.into())
	}
}

#[filen_macros::js_exports]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")
)]
#[cfg_attr(feature = "uniffi", uniffi::export)]
impl JsClient {
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "trashFile")
	)]
	pub async fn trash_file(&self, file: File) -> Result<File, Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			let mut file = file.try_into()?;
			this.trash_file(&mut file).await?;
			Ok(file.into())
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "restoreFile")
	)]
	pub async fn restore_file(&self, file: File) -> Result<File, Error> {
		let this = self.inner();

		do_on_commander(move || async move {
			let mut file = file.try_into()?;
			this.restore_file(&mut file).await?;
			Ok(file.into())
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "moveFile")
	)]
	pub async fn move_file(&self, file: File, new_parent: AnyNormalDir) -> Result<File, Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			let mut file = file.try_into()?;
			this.move_file(&mut file, &DirType::<'static, Normal>::from(new_parent))
				.await?;
			Ok(file.into())
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "deleteFilePermanently")
	)]
	pub async fn delete_file_permanently(&self, file: File) -> Result<(), Error> {
		let this = self.inner();
		do_on_commander(move || async move { this.delete_file_permanently(file.try_into()?).await })
			.await
	}

	#[cfg(feature = "uniffi")]
	pub async fn upload_file_from_bytes(
		&self,
		data: Vec<u8>,
		params: UploadFileParams,
	) -> Result<File, Error> {
		let this = self.inner();
		params
			.managed_future
			.into_js_managed_commander_future(move || async move {
				let builder = params.file_builder_params.into_file_builder(&this)?;
				this.upload_file(builder, &data).await
			})
			.await
			.map(Into::into)
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "updateFileMetadata")
	)]
	pub async fn update_file_metadata(
		&self,
		file: File,
		changes: FileMetaChanges,
	) -> Result<File, Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			let mut file = file.try_into()?;
			this.update_file_metadata(&mut file, changes.try_into()?)
				.await?;
			Ok(file.into())
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "listFileVersions")
	)]
	pub async fn list_file_versions(&self, file: File) -> Result<Vec<FileVersion>, Error> {
		let this = self.inner();
		do_on_commander(move || async move {
			let file = file.try_into()?;
			let versions = this.list_file_versions(&file).await?;
			Ok(versions.into_iter().map(FileVersion::from).collect())
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "restoreFileVersion")
	)]
	pub async fn restore_file_version(
		&self,
		file: File,
		version: FileVersion,
	) -> Result<File, Error> {
		let this = self.inner();
		let mut file = file.try_into()?;
		let version = version.try_into()?;

		do_on_commander(move || async move {
			this.restore_file_version(&mut file, version).await?;
			Ok(file.into())
		})
		.await
	}

	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "deleteFileVersion")
	)]
	pub async fn delete_file_version(&self, version: FileVersion) -> Result<(), Error> {
		let this = self.inner();
		let version = version.try_into()?;

		do_on_commander(move || async move { this.delete_file_version(version).await }).await
	}
}

async fn download_file_generic<T>(
	client: Arc<T>,
	file: AnyFile,
	managed_future: Option<ManagedFuture>,
) -> Result<Vec<u8>, Error>
where
	T: SharedClient + Send + Sync + 'static,
{
	let lane = managed_future
		.as_ref()
		.map_or(Lane::File, ManagedFuture::download_lane);
	let fut = move || async move {
		let file = RemoteFileType::try_from(file)?;
		TransferNet::current_or_new()
			.in_lane(lane)
			.scope(client.download_file(&file))
			.await
	};

	if let Some(managed_future) = managed_future {
		let res = managed_future.into_js_managed_commander_future(fut);
		#[cfg(all(target_family = "wasm", target_os = "unknown"))]
		{
			res?.await
		}
		#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
		{
			res.await
		}
	} else {
		do_on_commander(fut).await
	}
}

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
async fn download_file_to_writer_generic<T>(
	client: Arc<T>,
	params: crate::js::DownloadFileStreamParams,
) -> Result<(), Error>
where
	T: SharedClient + Send + Sync + 'static,
{
	// we handle the progress callback here because it's easier to not have to spawn another local task
	// to pass through the progress updates
	let progress_callback = params.progress.map(|progress| {
		move |bytes: u64| {
			let _ = progress.call1(&JsValue::UNDEFINED, &bytes.into());
		}
	});

	let (mut writer, result_receiver) = crate::js::stream_writer(
		params.writer,
		progress_callback,
		"got error when converting to WritableStream",
	)?;
	// The download reports on the commander, where the JS function cannot go.
	let (network_sender, network_delivered) = network_dispatch(params.on_network_state);
	let lane = params.managed_future.download_lane();

	let downloaded = params
		.managed_future
		.into_js_managed_commander_future(move || async move {
			let file = RemoteFileType::try_from(params.file)?;
			network_transfer(network_sender)
				.in_lane(lane)
				.scope(client.download_file_to_writer_for_range(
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
		.await;
	if let Some(delivered) = network_delivered {
		let _ = delivered.await;
	}
	downloaded
}

#[filen_macros::js_exports]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")
)]
#[cfg_attr(feature = "uniffi", uniffi::export)]
impl JsClient {
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "downloadFile")
	)]
	pub async fn download_file_to_bytes(
		&self,
		file: AnyFile,
		managed_future: Option<ManagedFuture>,
	) -> Result<Vec<u8>, Error> {
		download_file_generic(self.inner(), file, managed_future).await
	}
}

#[filen_macros::js_exports]
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_class = "Client")]
impl JsClient {
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "downloadFileToWriter")]
	pub async fn download_file_to_writer(
		&self,
		params: crate::js::DownloadFileStreamParams,
	) -> Result<(), Error> {
		download_file_to_writer_generic(self.inner(), params).await
	}
}

#[filen_macros::js_exports]
#[cfg_attr(
	all(target_family = "wasm", target_os = "unknown"),
	wasm_bindgen::prelude::wasm_bindgen(js_class = "UnauthClient")
)]
#[cfg_attr(feature = "uniffi", uniffi::export)]
impl UnauthJsClient {
	#[cfg_attr(
		all(target_family = "wasm", target_os = "unknown"),
		wasm_bindgen::prelude::wasm_bindgen(js_name = "downloadFile")
	)]
	pub async fn download_file(
		&self,
		file: AnyFile,
		managed_future: Option<ManagedFuture>,
	) -> Result<Vec<u8>, Error> {
		download_file_generic(self.inner(), file, managed_future).await
	}
}

#[filen_macros::js_exports]
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
#[wasm_bindgen::prelude::wasm_bindgen(js_class = "UnauthClient")]
impl UnauthJsClient {
	#[wasm_bindgen::prelude::wasm_bindgen(js_name = "downloadFileToWriter")]
	pub async fn download_file_to_writer(
		&self,
		params: crate::js::DownloadFileStreamParams,
	) -> Result<(), Error> {
		download_file_to_writer_generic(self.inner(), params).await
	}
}

#[cfg(all(test, feature = "uniffi"))]
mod tests {
	use std::{
		cell::RefCell,
		num::{NonZeroU32, NonZeroUsize},
		pin::pin,
		sync::atomic::{AtomicUsize, Ordering},
		time::Duration,
	};

	use filen_types::fs::Uuid;
	use futures::{AsyncReadExt, TryStreamExt, stream};

	use super::*;
	use crate::{
		ErrorKind,
		auth::{
			Client,
			http::ClientConfig,
			test_support::offline_client,
			unauth::{self, test_support::is_lock_request_failure},
		},
		consts::CHUNK_SIZE_U64,
		fs::file::RemoteFile,
		js::stream_pump::pump_stream,
		network::{PauseClock, TransferNet, polled_with_pause},
		schedule::Priority,
	};

	/// A reader over `items`, its channel closed after the last one as the pump closes it at the
	/// end of the stream.
	fn stream_reader(items: Vec<Result<Vec<u8>, Error>>) -> StreamReader {
		// a channel has room for one item at least
		let (sender, receiver) = tokio::sync::mpsc::channel(items.len().max(1));
		for item in items {
			sender
				.try_send(item)
				.expect("the channel has room for every item");
		}
		StreamReader {
			receiver,
			leftover: Bytes::new(),
		}
	}

	fn read_error() -> Error {
		Error::custom(ErrorKind::IO, "error reading from stream: broken")
	}

	#[test]
	fn upload_progress_reaches_js_as_a_running_total_ending_at_the_bytes_uploaded() {
		let reported = RefCell::new(Vec::new());
		let mut report = running_total(|total| reported.borrow_mut().push(total));
		// as the writer reports: the bytes uploaded since its last report, once a chunk or a few
		// are up, and what the throttle held back at the end
		for delta in [2 * CHUNK_SIZE_U64, CHUNK_SIZE_U64, 5] {
			report(delta);
		}
		drop(report);
		assert_eq!(reported.into_inner(), [2_097_152, 3_145_728, 3_145_733]);
	}

	#[test]
	fn upload_progress_saturates_rather_than_wrapping_past_u64_max() {
		let reported = RefCell::new(Vec::new());
		let mut report = running_total(|total| reported.borrow_mut().push(total));
		report(u64::MAX - 1);
		report(5);
		drop(report);
		assert_eq!(reported.into_inner(), [u64::MAX - 1, u64::MAX]);
	}

	#[tokio::test]
	async fn a_stream_reader_reads_every_chunk_in_order_then_ends() {
		let mut reader = stream_reader(vec![Ok(b"hello ".to_vec()), Ok(b"world".to_vec())]);
		let mut read = Vec::new();
		reader.read_to_end(&mut read).await.unwrap();
		assert_eq!(read, b"hello world");
	}

	#[tokio::test]
	async fn a_stream_reader_hands_out_a_chunk_larger_than_the_buffer_in_parts() {
		let mut reader = stream_reader(vec![Ok(b"abcdef".to_vec())]);
		let mut buf = [0u8; 4];
		assert_eq!(reader.read(&mut buf).await.unwrap(), 4);
		assert_eq!(&buf, b"abcd");
		assert_eq!(reader.read(&mut buf).await.unwrap(), 2);
		assert_eq!(&buf[..2], b"ef");
		assert_eq!(reader.read(&mut buf).await.unwrap(), 0);
	}

	#[tokio::test]
	async fn a_stream_reader_fails_on_a_read_error_instead_of_ending() {
		let mut reader = stream_reader(vec![Ok(b"partial".to_vec()), Err(read_error())]);
		let mut buf = [0u8; 16];
		assert_eq!(reader.read(&mut buf).await.unwrap(), 7);
		let error = Error::from(reader.read(&mut buf).await.unwrap_err());
		assert_eq!(error.kind(), ErrorKind::IO);
		assert_eq!(
			error.to_string(),
			"Error of kind IO: context: error reading from stream: broken"
		);
	}

	#[tokio::test]
	async fn an_upload_from_a_stream_that_fails_ends_with_the_read_error() {
		let client = offline_client();
		let builder = client
			.make_file_builder("payload.bin", Uuid::from_u128(1))
			.unwrap();
		let mut reader = stream_reader(vec![Ok(vec![7u8; 1024]), Err(read_error())]);

		let error = client
			.upload_file_from_reader(builder, &mut reader, None, None)
			.await
			.unwrap_err();

		assert_eq!(error.kind(), ErrorKind::IO);
		assert_eq!(
			error.to_string(),
			"Error of kind IO: context: error reading from stream: broken"
		);
	}

	#[tokio::test]
	async fn an_upload_pumped_from_a_stream_that_fails_ends_with_the_read_error() {
		let client = offline_client();
		let builder = client
			.make_file_builder("payload.bin", Uuid::from_u128(1))
			.unwrap();
		let source = stream::iter([Ok(vec![7u8; 1024]), Err(std::io::Error::other("broken"))])
			.into_async_read();
		let (sender, receiver) = tokio::sync::mpsc::channel(10);
		let mut reader = StreamReader {
			receiver,
			leftover: Bytes::new(),
		};

		let ((), uploaded) = tokio::join!(
			pump_stream(source, None, sender),
			client.upload_file_from_reader(builder, &mut reader, None, None),
		);

		let error = uploaded.unwrap_err();
		assert_eq!(error.kind(), ErrorKind::IO);
		assert_eq!(
			error.to_string(),
			"Error of kind IO: context: error reading from stream: Custom { kind: Other, error: \"broken\" }"
		);
	}

	/// Uploads a stream of 64 KiB chunks that breaks after `chunks` of them, pumped as the web
	/// build pumps one, counting in `reads` how often the stream was read.
	async fn upload_counting_reads(
		client: &Client,
		chunks: usize,
		known_size: Option<u64>,
		reads: &Arc<AtomicUsize>,
	) -> Result<RemoteFile, Error> {
		let builder = client.make_file_builder("payload.bin", Uuid::from_u128(1))?;
		let reads = Arc::clone(reads);
		let open = move || {
			let source = stream::iter((0..=chunks).map(move |chunk| {
				reads.fetch_add(1, Ordering::Relaxed);
				if chunk < chunks {
					Ok(vec![7u8; 64 * 1024])
				} else {
					Err(std::io::Error::other("broken"))
				}
			}));
			let (sender, receiver) = tokio::sync::mpsc::channel(10);
			tokio::spawn(pump_stream(source.into_async_read(), known_size, sender));
			StreamReader {
				receiver,
				leftover: Bytes::new(),
			}
		};
		client
			.upload_file_in_turn(builder, open, None, known_size)
			.await
	}

	/// Runs `upload` until nothing more happens, which must leave it waiting.
	async fn left_waiting(upload: impl Future<Output = Result<RemoteFile, Error>>) {
		let waited = tokio::time::timeout(Duration::from_secs(60), upload).await;
		assert!(waited.is_err(), "the upload did not wait: {waited:?}");
	}

	#[tokio::test(start_paused = true)]
	async fn uploads_waiting_for_a_slot_read_nothing_of_their_streams() {
		let client = offline_client();
		let slots = client.client().state().file_slots();
		slots.set_cap(NonZeroUsize::new(1));
		let moving = TransferNet::new(None).take_turn(slots).await;
		let reads = Arc::new(AtomicUsize::new(0));
		let mut waiting =
			pin!(futures::future::join_all((0..50).map(|_| {
				upload_counting_reads(&client, 4, Some(CHUNK_SIZE_U64), &reads)
			})));

		let waited = tokio::time::timeout(Duration::from_secs(60), waiting.as_mut()).await;
		assert!(waited.is_err());
		assert_eq!(slots.queued(), 50);
		assert_eq!(reads.load(Ordering::Relaxed), 0);

		// each reads its stream, to the break after its 4 chunks, once it has the slot
		drop(moving);
		for uploaded in waiting.await {
			assert_eq!(uploaded.unwrap_err().kind(), ErrorKind::IO);
		}
		assert_eq!(reads.load(Ordering::Relaxed), 50 * 5);
	}

	#[tokio::test(start_paused = true)]
	async fn uploads_waiting_for_memory_read_nothing_of_their_streams() {
		let client = offline_client();
		let state = client.client().state();
		assert_eq!(state.file_slots().cap(), None);
		let memory = state.memory_semaphore();
		let held = memory.try_acquire(memory.available_permits(), Priority::LAST);
		let reads = Arc::new(AtomicUsize::new(0));
		// of a known size, and of one only its end tells
		for known_size in [Some(CHUNK_SIZE_U64), None] {
			left_waiting(upload_counting_reads(&client, 4, known_size, &reads)).await;
		}
		assert_eq!(reads.load(Ordering::Relaxed), 0);

		drop(held);
		let uploaded = upload_counting_reads(&client, 4, None, &reads).await;
		assert_eq!(uploaded.unwrap_err().kind(), ErrorKind::IO);
		assert_eq!(reads.load(Ordering::Relaxed), 5);
	}

	#[tokio::test(start_paused = true)]
	async fn an_upload_dropped_while_it_waits_leaves_the_line_with_its_stream_unread() {
		let client = offline_client();
		let state = client.client().state();
		let slots = state.file_slots();
		slots.set_cap(NonZeroUsize::new(1));
		let free = state.memory_semaphore().available_permits();
		let moving = TransferNet::new(None).take_turn(slots).await;
		let reads = Arc::new(AtomicUsize::new(0));

		// dropped as its wait times out
		left_waiting(upload_counting_reads(&client, 4, None, &reads)).await;

		assert_eq!(slots.queued(), 0);
		drop(moving);
		assert_eq!(slots.running(), 0);
		assert_eq!(state.memory_semaphore().available_permits(), free);
		assert_eq!(reads.load(Ordering::Relaxed), 0);
	}

	#[tokio::test(start_paused = true)]
	async fn an_upload_paused_while_it_waits_reads_its_stream_only_once_resumed() {
		let client = offline_client();
		let slots = client.client().state().file_slots();
		slots.set_cap(NonZeroUsize::new(1));
		let moving = TransferNet::new(None).take_turn(slots).await;
		let reads = Arc::new(AtomicUsize::new(0));
		let mut clock = PauseClock::default();
		let mut upload = pin!(upload_counting_reads(&client, 4, None, &reads));
		let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
		assert!(polled_with_pause(&mut clock, || upload.as_mut().poll(&mut cx)).is_pending());

		clock.set(true);
		drop(moving);
		// a pump started by then would read
		tokio::task::yield_now().await;
		// the slot is free, and the paused upload has not taken it
		assert_eq!(slots.running(), 0);
		assert_eq!(reads.load(Ordering::Relaxed), 0);

		clock.set(false);
		let uploaded =
			std::future::poll_fn(|cx| polled_with_pause(&mut clock, || upload.as_mut().poll(cx)))
				.await;
		assert_eq!(uploaded.unwrap_err().kind(), ErrorKind::IO);
		assert_eq!(reads.load(Ordering::Relaxed), 5);
	}

	#[tokio::test(start_paused = true)]
	async fn an_empty_stream_uploads_whether_its_size_is_known_or_not() {
		// whose requests are refused on this machine: finishing the file asks for the drive lock
		let client = unauth::test_support::offline_client();
		for known_size in [Some(0), None] {
			let builder = client
				.make_file_builder("empty.bin", Uuid::from_u128(1))
				.unwrap();
			let error = client
				.upload_file_in_turn(builder, || stream_reader(Vec::new()), None, known_size)
				.await
				.unwrap_err();
			assert!(is_lock_request_failure(&error), "{error}");
		}
	}

	/// A chunk of a stream that may be empty is paced by what it holds, not ahead as a full one.
	#[tokio::test(start_paused = true)]
	async fn empty_uploads_of_an_unknown_size_wait_for_no_bandwidth() {
		let mut unauthed = unauth::test_support::offline_unauthed_with(
			ClientConfig::default().with_upload(NonZeroU32::new(100)),
		);
		unauthed.state.paces_whole_chunks = true;
		let client = unauth::test_support::logged_in(unauthed);
		let start = tokio::time::Instant::now();
		let opened = RefCell::new(Vec::new());
		let uploads = futures::future::join_all((0..3).map(|_| async {
			let builder = client.make_file_builder("empty.bin", Uuid::from_u128(1))?;
			let open = || {
				opened.borrow_mut().push(start.elapsed());
				let (sender, receiver) = tokio::sync::mpsc::channel(1);
				// a stream's end comes from its own thread, once every upload has asked to move
				tokio::spawn(async move { drop(sender) });
				StreamReader {
					receiver,
					leftover: Bytes::new(),
				}
			};
			client.upload_file_in_turn(builder, open, None, None).await
		}))
		.await;

		assert_eq!(*opened.borrow(), [Duration::ZERO; 3]);
		for uploaded in uploads {
			let error = uploaded.unwrap_err();
			assert!(is_lock_request_failure(&error), "{error}");
		}
	}

	#[tokio::test(start_paused = true)]
	async fn an_empty_upload_waits_for_its_slot_but_for_no_memory() {
		let client = unauth::test_support::offline_client();
		let state = client.client().state();
		let slots = state.file_slots();
		slots.set_cap(NonZeroUsize::new(1));
		let memory = state.memory_semaphore();
		let _held = memory.try_acquire(memory.available_permits(), Priority::LAST);
		let moving = TransferNet::new(None).take_turn(slots).await;
		let opened = RefCell::new(false);
		let builder = client
			.make_file_builder("empty.bin", Uuid::from_u128(1))
			.unwrap();
		let open = || {
			*opened.borrow_mut() = true;
			stream_reader(Vec::new())
		};
		let mut upload = pin!(client.upload_file_in_turn(builder, open, None, Some(0)));

		let waited = tokio::time::timeout(Duration::from_secs(60), upload.as_mut()).await;
		assert!(waited.is_err());
		assert!(!*opened.borrow());

		drop(moving);
		let error = upload.await.unwrap_err();
		assert!(is_lock_request_failure(&error), "{error}");
		assert!(*opened.borrow());
	}

	#[tokio::test(start_paused = true)]
	async fn a_photo_waiting_to_upload_starts_its_exif_parser_only_with_its_turn() {
		let client = offline_client();
		let slots = client.client().state().file_slots();
		slots.set_cap(NonZeroUsize::new(1));
		let moving = TransferNet::new(None).take_turn(slots).await;
		let tasks = tokio::runtime::Handle::current().metrics();
		let tasks_at_open = RefCell::new(None);
		let builder = client
			.make_file_builder("photo.jpg", Uuid::from_u128(1))
			.unwrap()
			.mime("image/jpeg".to_string());
		let open = || {
			*tasks_at_open.borrow_mut() = Some(tasks.num_alive_tasks());
			stream_reader(vec![Err(read_error())])
		};
		let mut upload = pin!(client.upload_file_in_turn(builder, open, None, Some(4)));

		let waited = tokio::time::timeout(Duration::from_secs(60), upload.as_mut()).await;
		assert!(waited.is_err());
		assert_eq!(tasks.num_alive_tasks(), 0);

		drop(moving);
		assert_eq!(upload.await.unwrap_err().kind(), ErrorKind::IO);
		assert_eq!(*tasks_at_open.borrow(), Some(1));
	}
}
