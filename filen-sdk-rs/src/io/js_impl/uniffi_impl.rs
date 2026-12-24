use std::{
	path::PathBuf,
	sync::{Arc, Mutex, OnceLock, PoisonError},
};

use tokio::sync::{mpsc::UnboundedSender, oneshot};

use crate::{
	Error,
	auth::{JsClient, js_impls::UnauthJsClient},
	fs::categories::{Category, NonRootItemType, fs::CategoryFS},
	io::{DirDownloadCallback, RemoteDirectory, RemoteFile, client_impl::IoSharedClientExt},
	js::{
		AnyDirWithContext, AnyFile, Dir, DirWithPath, File, FileBuilderParamsOptionalName,
		FileWithPath, LinkedFile, ManagedFuture, NonRootDir, NonRootItem, spawn_ordered_dispatch,
		with_ordered_dispatch,
	},
	network::{TransferNet, TransferNetListener, TransferNetState},
	schedule::Lane,
	util::MaybeSendCallback,
};

use super::{DownloadError, PathToStringExt, UploadError};

/// Hears what a directory upload does: one call at a time, in the order the upload made them, and
/// all of them before the upload's call returns, unless it was aborted.
#[uniffi::export(with_foreign)]
pub trait JsDirUploadCallback: Send + Sync {
	fn on_scan_progress(&self, known_dirs: u64, known_files: u64, known_bytes: u64);
	fn on_scan_errors(&self, errors: Vec<Arc<Error>>);
	fn on_scan_complete(&self, total_dirs: u64, total_files: u64, total_bytes: u64);
	fn on_upload_update(
		&self,
		uploaded_dirs: Vec<Dir>,
		uploaded_files: Vec<File>,
		uploaded_bytes: u64,
	);
	fn on_upload_errors(&self, errors: Vec<UploadError>);
	/// The upload's requests started or stopped waiting for the network (see
	/// [`TransferNetState`]). Only changes are reported, in order.
	fn on_network_state(&self, state: TransferNetState);
}

/// One call of a directory transfer's callback `C`.
type CallbackCall<C> = Box<dyn FnOnce(&C) + Send>;

/// Hands the calls of a directory transfer's callback `C` to the thread that makes them (see
/// [`run_dir_transfer`]).
struct CallbackCalls<C: ?Sized>(UnboundedSender<CallbackCall<C>>);

impl<C: ?Sized + 'static> CallbackCalls<C> {
	fn send(&self, call: impl FnOnce(&C) + Send + 'static) {
		// the dispatch runs until its last sender is dropped
		let _ = self.0.send(Box::new(call));
	}
}

/// Runs the directory transfer `transfer` builds around the [`CallbackCalls`] it is handed. Its
/// calls reach `callback` in the order it made them, its network states through
/// `on_network_state` among them, on a thread of their own (a foreign callback may block).
/// Returns once each was delivered, whether the transfer succeeded or failed: the app counts the
/// errors it heard of when the call settles.
///
/// Dropped, as an abort drops it, it waits for no callback.
async fn run_dir_transfer<C, Fut>(
	callback: Arc<C>,
	on_network_state: fn(&C, TransferNetState),
	transfer: impl FnOnce(CallbackCalls<C>) -> Fut,
) -> Fut::Output
where
	C: ?Sized + Send + Sync + 'static,
	Fut: Future,
{
	with_ordered_dispatch(
		move |call: CallbackCall<C>| call(&callback),
		|sender| {
			let states = CallbackCalls(sender.clone());
			let listener: TransferNetListener = Arc::new(move |state| {
				states.send(move |callback| on_network_state(callback, state));
			});
			TransferNet::new(Some(listener)).scope(transfer(CallbackCalls(sender)))
		},
	)
	.await
}

impl crate::io::DirUploadCallback for CallbackCalls<dyn JsDirUploadCallback> {
	fn on_scan_progress(&self, known_dirs: u64, known_files: u64, known_bytes: u64) {
		self.send(move |callback| {
			callback.on_scan_progress(known_dirs, known_files, known_bytes);
		});
	}

	fn on_scan_errors(&self, errors: Vec<Error>) {
		self.send(move |callback| {
			callback.on_scan_errors(errors.into_iter().map(Arc::new).collect());
		});
	}

	fn on_scan_complete(&self, total_dirs: u64, total_files: u64, total_bytes: u64) {
		self.send(move |callback| {
			callback.on_scan_complete(total_dirs, total_files, total_bytes);
		});
	}

	fn on_upload_update(
		&self,
		uploaded_dirs: Vec<RemoteDirectory>,
		uploaded_files: Vec<RemoteFile>,
		uploaded_bytes: u64,
	) {
		self.send(move |callback| {
			callback.on_upload_update(
				uploaded_dirs.into_iter().map(|d| d.into()).collect(),
				uploaded_files.into_iter().map(|f| f.into()).collect(),
				uploaded_bytes,
			);
		});
	}

	fn on_upload_errors(&self, errors: Vec<(PathBuf, Error)>) {
		self.send(move |callback| {
			callback.on_upload_errors(
				errors
					.into_iter()
					.map(|(path, e)| UploadError {
						path: path.into_string_lossy(),
						error: Arc::new(e),
					})
					.collect(),
			);
		});
	}
}

/// Hears what a directory download does: one call at a time, in the order the download made them,
/// and all of them before the download's call returns, unless it was aborted.
#[uniffi::export(with_foreign)]
pub trait JsDirDownloadCallback: Send + Sync {
	/// Called periodically while /dir/download is listing the directory contents
	fn on_query_download_progress(&self, known_bytes: u64, total_bytes: Option<u64>);
	/// Called during tree building
	fn on_scan_progress(&self, known_dirs: u64, known_files: u64, known_bytes: u64);
	/// Called when errors occur during tree building
	fn on_scan_errors(&self, errors: Vec<Arc<Error>>);
	/// Called when tree building is complete
	fn on_scan_complete(&self, total_dirs: u64, total_files: u64, total_bytes: u64);
	/// Called periodically during the download process
	fn on_download_update(
		&self,
		downloaded_dirs: Vec<DirWithPath>,
		downloaded_files: Vec<FileWithPath>,
		downloaded_bytes: u64,
	);
	/// Called when errors occur during the download process
	fn on_download_errors(&self, errors: Vec<DownloadError>);
	/// The download's requests started or stopped waiting for the network (see
	/// [`TransferNetState`]). Only changes are reported, in order.
	fn on_network_state(&self, state: TransferNetState);
}

impl<Cat: CategoryFS> DirDownloadCallback<Cat> for CallbackCalls<dyn JsDirDownloadCallback>
where
	Cat::File: Into<File>,
	Cat::Dir: Into<NonRootDir>,
	NonRootItemType<'static, Cat>: Into<NonRootItem>,
{
	fn on_query_download_progress(&self, known_bytes: u64, total_bytes: Option<u64>) {
		self.send(move |callback| {
			callback.on_query_download_progress(known_bytes, total_bytes);
		});
	}

	fn on_scan_progress(&self, known_dirs: u64, known_files: u64, known_bytes: u64) {
		self.send(move |callback| {
			callback.on_scan_progress(known_dirs, known_files, known_bytes);
		});
	}

	fn on_scan_errors(&self, errors: Vec<Error>) {
		self.send(move |callback| {
			callback.on_scan_errors(errors.into_iter().map(Arc::new).collect());
		});
	}

	fn on_scan_complete(&self, total_dirs: u64, total_files: u64, total_bytes: u64) {
		self.send(move |callback| {
			callback.on_scan_complete(total_dirs, total_files, total_bytes);
		});
	}

	fn on_download_update(
		&self,
		downloaded_dirs: Vec<(<Cat as Category>::Dir, String)>,
		downloaded_files: Vec<(<Cat as Category>::File, String)>,
		downloaded_bytes: u64,
	) {
		self.send(move |callback| {
			callback.on_download_update(
				downloaded_dirs
					.into_iter()
					.map(|(dir, path)| DirWithPath {
						path,
						dir: dir.into(),
					})
					.collect(),
				downloaded_files
					.into_iter()
					.map(|(file, path)| FileWithPath {
						path,
						file: file.into(),
					})
					.collect(),
				downloaded_bytes,
			);
		});
	}

	fn on_download_errors(&self, errors: Vec<(Error, String, NonRootItemType<'static, Cat>)>) {
		self.send(move |callback| {
			callback.on_download_errors(
				errors
					.into_iter()
					.map(|(e, path, object)| DownloadError {
						error: Arc::new(e),
						path,
						item: object.into(),
					})
					.collect(),
			);
		});
	}
}

#[uniffi::export(with_foreign)]
pub trait JsFileDownloadCallback: Send + Sync {
	/// `downloaded_bytes` is a **delta** — the number of plaintext bytes downloaded *since the
	/// previous call*, not a running total. Accumulate the values to obtain overall progress
	/// (`sum == file size` once the transfer completes).
	///
	/// This differs from the wasm/service-worker stream download callbacks, which report the
	/// **cumulative** total transferred so far. Treating this delta as a cumulative total leaves
	/// progress stuck near zero.
	fn on_update(&self, downloaded_bytes: u64);
	/// The download's requests started or stopped waiting for the network (see
	/// [`TransferNetState`]). Only changes are reported, in order.
	fn on_network_state(&self, state: TransferNetState);
}

#[uniffi::export(with_foreign)]
pub trait JsFileUploadCallback: Send + Sync {
	/// `uploaded_bytes` is a **delta** — the number of plaintext bytes uploaded *since the
	/// previous call*, not a running total. Accumulate the values to obtain overall progress
	/// (`sum == file size` once the transfer completes).
	///
	/// This differs from the wasm/service-worker stream upload callbacks, which report the
	/// **cumulative** total transferred so far. Treating this delta as a cumulative total leaves
	/// progress stuck near zero.
	fn on_update(&self, uploaded_bytes: u64);
	/// The upload's requests started or stopped waiting for the network (see
	/// [`TransferNetState`]). Only changes are reported, in order.
	fn on_network_state(&self, state: TransferNetState);
}

/// The transfer of a call, with what tells when every network state it reported was delivered.
struct Reporting {
	net: TransferNet,
	/// Resolves once the dispatch thread has delivered every state, when one was started.
	delivered: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
}

impl Reporting {
	/// A transfer that reports nothing.
	fn silent() -> Self {
		Self {
			net: TransferNet::new(None),
			delivered: Arc::default(),
		}
	}

	/// The transfer a call's requests belong to, its network states handed to `deliver` in
	/// order, on a thread of their own (a foreign callback may block). The thread starts with the
	/// first state: most transfers never report one.
	fn to(deliver: impl Fn(TransferNetState) + Send + Sync + 'static) -> Self {
		let deliver = Arc::new(deliver);
		let dispatch = OnceLock::new();
		let delivered: Arc<Mutex<Option<oneshot::Receiver<()>>>> = Arc::default();
		let handled = Arc::clone(&delivered);
		let listener: TransferNetListener = Arc::new(move |state| {
			let sender = dispatch.get_or_init(|| {
				let deliver = Arc::clone(&deliver);
				let (sender, done) = spawn_ordered_dispatch(move |state| deliver(state));
				*handled.lock().unwrap_or_else(PoisonError::into_inner) = Some(done);
				sender
			});
			// the dispatch runs until this listener, its only sender, is dropped
			let _ = sender.send(state);
		});
		Self {
			net: TransferNet::new(Some(listener)),
			delivered,
		}
	}

	/// The call's transfer, as `lane`'s.
	fn in_lane(self, lane: Lane) -> Self {
		Self {
			net: self.net.in_lane(lane),
			..self
		}
	}

	/// Runs `fut` as the call's transfer, and returns once every network state it reported was
	/// delivered: none comes after the call settles.
	async fn run<T>(self, fut: impl Future<Output = T>) -> T {
		let output = self.net.scope(fut).await;
		let done = self
			.delivered
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.take();
		if let Some(done) = done {
			let _ = done.await;
		}
		output
	}
}

/// The transfer of a file download, reporting its network states to `callback`.
fn download_transfer(callback: Option<&Arc<dyn JsFileDownloadCallback>>) -> Reporting {
	match callback {
		Some(callback) => {
			let callback = Arc::clone(callback);
			Reporting::to(move |state| callback.on_network_state(state))
		}
		None => Reporting::silent(),
	}
}

/// The progress callback of a file download, calling `callback` off the runtime's threads.
fn download_progress(callback: Arc<dyn JsFileDownloadCallback>) -> MaybeSendCallback<'static, u64> {
	Arc::new(move |downloaded_bytes| {
		let inner_cb = Arc::clone(&callback);
		tokio::task::spawn_blocking(move || {
			JsFileDownloadCallback::on_update(inner_cb.as_ref(), downloaded_bytes);
		});
	})
}

#[uniffi::export]
impl JsClient {
	pub async fn upload_dir_recursively(
		&self,
		dir_path: String,
		callback: Arc<dyn JsDirUploadCallback>,
		target: Dir,
		managed_future: ManagedFuture,
	) -> Result<(), Error> {
		let this = self.inner();
		managed_future
			.into_js_managed_commander_future(move || {
				run_dir_transfer(
					callback,
					JsDirUploadCallback::on_network_state,
					move |calls| async move { super::upload_dir(this, dir_path, target, &calls).await },
				)
			})
			.await
	}

	pub async fn download_dir_recursively(
		&self,
		dir_path: String,
		callback: Arc<dyn JsDirDownloadCallback>,
		target: AnyDirWithContext,
		managed_future: ManagedFuture,
	) -> Result<(), Error> {
		let this = self.inner();
		managed_future
			.into_js_managed_commander_future(move || {
				run_dir_transfer(
					callback,
					JsDirDownloadCallback::on_network_state,
					move |calls| async move {
						super::download_dir(this, dir_path, target, &calls).await
					},
				)
			})
			.await
	}

	pub async fn upload_file(
		&self,
		params: FileBuilderParamsOptionalName,
		file_path: String,
		callback: Option<Arc<dyn JsFileUploadCallback>>,
		managed_future: ManagedFuture,
	) -> Result<File, Error> {
		let this = self.inner();
		managed_future
			.into_js_managed_commander_future(move || async move {
				let reporting = match &callback {
					Some(cb) => {
						let cb = Arc::clone(cb);
						Reporting::to(move |state| cb.on_network_state(state))
					}
					None => Reporting::silent(),
				};
				let callback = callback.map(|cb| {
					Arc::new(move |uploaded_bytes| {
						let inner_cb = Arc::clone(&cb);
						tokio::task::spawn_blocking(move || {
							JsFileUploadCallback::on_update(inner_cb.as_ref(), uploaded_bytes);
						});
					}) as MaybeSendCallback<'static, u64>
				});
				reporting
					.run(super::upload_file(this, params, file_path, callback))
					.await
			})
			.await
	}

	pub async fn download_file_to_path(
		&self,
		file: AnyFile,
		file_path: String,
		callback: Option<Arc<dyn JsFileDownloadCallback>>,
		managed_future: ManagedFuture,
	) -> Result<(), Error> {
		let this = self.inner();
		let lane = managed_future.download_lane();
		managed_future
			.into_js_managed_commander_future(move || async move {
				download_transfer(callback.as_ref())
					.in_lane(lane)
					.run(super::download_file_to_path(
						this,
						file,
						file_path,
						callback.map(download_progress),
					))
					.await
			})
			.await
	}
}

#[uniffi::export]
impl UnauthJsClient {
	pub async fn download_file_to_path(
		&self,
		file: LinkedFile,
		file_path: String,
		callback: Option<Arc<dyn JsFileDownloadCallback>>,
		managed_future: ManagedFuture,
	) -> Result<(), Error> {
		let this = self.inner();
		let lane = managed_future.download_lane();
		managed_future
			.into_js_managed_commander_future(move || async move {
				let file: crate::fs::file::LinkedFile = file.try_into()?;
				download_transfer(callback.as_ref())
					.in_lane(lane)
					.run(this.download_file_to_path(
						&file,
						file_path.as_ref(),
						callback.map(download_progress),
					))
					.await
			})
			.await
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use filen_types::fs::Uuid;
	use tokio::sync::mpsc;

	use super::*;
	use crate::{
		ErrorKind,
		auth::{
			http::test_support::single_attempt,
			unauth::test_support::{is_lock_request_failure, logged_in, offline_unauthed},
		},
		fs::{categories::Normal, drive_job::test_support::drive_dir},
		js::ManagedAbortController,
	};

	/// Every state a call's transfer reported, its end included, is delivered before the call
	/// returns, in order.
	#[tokio::test(flavor = "multi_thread")]
	async fn a_call_returns_once_its_network_states_were_delivered() {
		let heard = Arc::new(Mutex::new(Vec::new()));
		let sink = Arc::clone(&heard);
		Reporting::to(move |state| {
			std::thread::sleep(std::time::Duration::from_millis(5));
			sink.lock().unwrap().push(state);
		})
		.run(async {
			crate::network::report_for_test(TransferNetState::WaitingForNetwork);
		})
		.await;
		assert_eq!(
			*heard.lock().unwrap(),
			[TransferNetState::WaitingForNetwork, TransferNetState::Ended]
		);
	}

	/// A directory transfer's callback, slow as a foreign one may be, that records its calls.
	#[derive(Default)]
	struct SlowCallback(Mutex<Vec<&'static str>>);

	impl SlowCallback {
		fn record(&self, call: &'static str) {
			std::thread::sleep(Duration::from_millis(20));
			self.0.lock().unwrap().push(call);
		}

		fn recorded(&self) -> Vec<&'static str> {
			self.0.lock().unwrap().clone()
		}
	}

	impl JsDirUploadCallback for SlowCallback {
		fn on_scan_progress(&self, _: u64, _: u64, _: u64) {
			self.record("scan progress");
		}
		fn on_scan_errors(&self, _: Vec<Arc<Error>>) {
			self.record("scan errors");
		}
		fn on_scan_complete(&self, _: u64, _: u64, _: u64) {
			self.record("scan complete");
		}
		fn on_upload_update(&self, _: Vec<Dir>, _: Vec<File>, _: u64) {
			self.record("update");
		}
		fn on_upload_errors(&self, _: Vec<UploadError>) {
			self.record("errors");
		}
		fn on_network_state(&self, _: TransferNetState) {
			self.record("network state");
		}
	}

	impl JsDirDownloadCallback for SlowCallback {
		fn on_query_download_progress(&self, _: u64, _: Option<u64>) {
			self.record("query progress");
		}
		fn on_scan_progress(&self, _: u64, _: u64, _: u64) {
			self.record("scan progress");
		}
		fn on_scan_errors(&self, _: Vec<Arc<Error>>) {
			self.record("scan errors");
		}
		fn on_scan_complete(&self, _: u64, _: u64, _: u64) {
			self.record("scan complete");
		}
		fn on_download_update(&self, _: Vec<DirWithPath>, _: Vec<FileWithPath>, _: u64) {
			self.record("update");
		}
		fn on_download_errors(&self, _: Vec<DownloadError>) {
			self.record("errors");
		}
		fn on_network_state(&self, _: TransferNetState) {
			self.record("network state");
		}
	}

	fn unmanaged() -> ManagedFuture {
		ManagedFuture {
			abort_signal: None,
			pause_signal: None,
			interactive: None,
		}
	}

	/// The scan of a directory with a dangling symlink reports an error; the upload then fails on
	/// the request for its drive lock, which no server answers.
	#[cfg(unix)]
	#[tokio::test(flavor = "multi_thread")]
	async fn a_failed_dir_upload_returns_once_its_calls_were_delivered() {
		let client = JsClient::new(logged_in(single_attempt(offline_unauthed())));
		let target = Dir::from(drive_dir(Uuid::from_u128(2), "target"));
		let dir = tempfile::tempdir().unwrap();
		std::os::unix::fs::symlink(dir.path().join("missing"), dir.path().join("link")).unwrap();
		let callback = Arc::new(SlowCallback::default());

		let error = client
			.upload_dir_recursively(
				dir.path().to_string_lossy().into_owned(),
				Arc::clone(&callback) as Arc<dyn JsDirUploadCallback>,
				target,
				unmanaged(),
			)
			.await
			.unwrap_err();

		assert!(is_lock_request_failure(&error), "{error}");
		assert_eq!(callback.recorded(), ["scan errors", "scan complete"]);
	}

	/// What a download reports last, the errors of its last files, is delivered before the call
	/// returns too, and its network states keep their place among its other calls.
	#[tokio::test(flavor = "multi_thread")]
	async fn a_dir_download_returns_once_its_calls_were_delivered_in_order() {
		let callback = Arc::new(SlowCallback::default());
		run_dir_transfer(
			Arc::clone(&callback) as Arc<dyn JsDirDownloadCallback>,
			JsDirDownloadCallback::on_network_state,
			|calls| async move {
				let calls: &dyn DirDownloadCallback<Normal> = &calls;
				calls.on_query_download_progress(1, None);
				calls.on_scan_progress(1, 1, 1);
				calls.on_scan_errors(Vec::new());
				calls.on_scan_complete(1, 1, 1);
				crate::network::report_for_test(TransferNetState::WaitingForNetwork);
				calls.on_download_update(Vec::new(), Vec::new(), 1);
				calls.on_download_errors(Vec::new());
			},
		)
		.await;
		assert_eq!(
			callback.recorded(),
			[
				"query progress",
				"scan progress",
				"scan errors",
				"scan complete",
				"network state",
				"update",
				"errors",
				"network state",
			]
		);
	}

	/// A callback that never returns holds back the calls after it and the end of the transfer,
	/// but not the app's way out of them.
	#[tokio::test(flavor = "multi_thread")]
	async fn an_abort_waits_for_no_callback() {
		/// Tells the test it was called, then never returns while the test runs.
		struct Stuck {
			entered: mpsc::UnboundedSender<()>,
			gate: Mutex<std::sync::mpsc::Receiver<()>>,
		}

		let controller = ManagedAbortController::new();
		let (entered, mut stuck) = mpsc::unbounded_channel();
		let (_open_gate, gate) = std::sync::mpsc::channel();
		let callback = Arc::new(Stuck {
			entered,
			gate: Mutex::new(gate),
		});
		let transfer = ManagedFuture {
			abort_signal: Some(Arc::new(controller.signal())),
			..unmanaged()
		}
		.into_js_managed_commander_future(move || {
			run_dir_transfer(
				callback,
				|_, _| {},
				|calls| async move {
					calls.send(|callback: &Stuck| {
						callback.entered.send(()).expect("the test listens");
						let _ = callback.gate.lock().unwrap().recv();
					});
					Ok::<_, Error>(())
				},
			)
		});
		let abort_once_stuck = async {
			stuck.recv().await.expect("the callback is called");
			controller.abort();
		};
		let (result, ()) = tokio::join!(transfer, abort_once_stuck);
		assert_eq!(result.unwrap_err().kind(), ErrorKind::Cancelled);
	}
}
